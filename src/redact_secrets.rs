#![allow(dead_code)]

use serde_json::{Map, Number, Value};
use std::sync::LazyLock;

const REDACTED: &str = "[REDACTED]";
const HIDDEN: &str = "[hidden for privacy]";

type U = u16;
type S = Vec<u16>;

fn u16s(s: &str) -> S {
    s.encode_utf16().collect()
}

fn from_u16(h: &[u16]) -> String {
    String::from_utf16_lossy(h)
}

mod jsre {
    pub const INF: u32 = u32::MAX;
    const UNSET: usize = usize::MAX;

    #[derive(Debug)]
    pub struct Set {
        ascii: u128,
        hi: Vec<(u16, u16)>,
        neg: bool,
        icase: bool,
    }

    fn single(mut it: impl Iterator<Item = char>) -> Option<u16> {
        let c = it.next()?;
        if it.next().is_some() || (c as u32) > 0xFFFF {
            return None;
        }
        Some(c as u32 as u16)
    }

    fn case_variants(c: u16) -> [Option<u16>; 2] {
        if c < 128 {
            if (c as u8).is_ascii_alphabetic() {
                [Some(c ^ 0x20), None]
            } else {
                [None, None]
            }
        } else {
            match char::from_u32(c as u32) {
                None => [None, None],
                Some(ch) => {
                    let up = single(ch.to_uppercase()).filter(|&v| v >= 128 && v != c);
                    let lo = single(ch.to_lowercase()).filter(|&v| v >= 128 && v != c);
                    [up, lo]
                }
            }
        }
    }

    fn canon(c: u16) -> u16 {
        if c < 128 {
            return if (c as u8).is_ascii_lowercase() { c - 32 } else { c };
        }
        match char::from_u32(c as u32).and_then(|ch| single(ch.to_uppercase())) {
            Some(u) if u >= 128 => u,
            _ => c,
        }
    }

    #[inline]
    fn eqi(a: u16, b: u16) -> bool {
        if a == b {
            return true;
        }
        if a < 128 && b < 128 {
            return (a ^ b) == 0x20 && ((a | 0x20) as u8).is_ascii_lowercase();
        }
        a >= 128 && b >= 128 && canon(a) == canon(b)
    }

    impl Set {
        fn new(mut r: Vec<(u16, u16)>, neg: bool, icase: bool) -> Set {
            r.sort();
            let mut merged: Vec<(u16, u16)> = Vec::new();
            for (a, b) in r {
                match merged.last_mut() {
                    Some(l) if (a as u32) <= l.1 as u32 + 1 => l.1 = l.1.max(b),
                    _ => merged.push((a, b)),
                }
            }
            let mut ascii = 0u128;
            let mut hi = Vec::new();
            for (a, b) in merged {
                if a < 128 {
                    for c in a..=b.min(127) {
                        ascii |= 1u128 << c;
                    }
                }
                if b >= 128 {
                    hi.push((a.max(128), b));
                }
            }
            Set { ascii, hi, neg, icase }
        }

        #[inline]
        fn raw(&self, c: u16) -> bool {
            if c < 128 {
                (self.ascii >> c) & 1 == 1
            } else {
                let i = self.hi.partition_point(|&(_, b)| b < c);
                i < self.hi.len() && self.hi[i].0 <= c
            }
        }

        #[inline]
        pub fn matches(&self, c: u16) -> bool {
            let mut m = self.raw(c);
            if !m && self.icase {
                m = case_variants(c).iter().flatten().any(|&v| self.raw(v));
            }
            m != self.neg
        }
    }

    #[derive(Debug)]
    enum Node {
        Empty,
        Lit(Vec<u16>),
        Any,
        Set(Set),
        Seq(Vec<Node>),
        Alt(Vec<Node>, Vec<(u128, bool, bool)>),
        Group(usize, Box<Node>),
        Repeat { node: Box<Node>, min: u32, max: u32, greedy: bool, glo: usize, ghi: usize },
        Bol,
        Eol,
        WordB,
        NotWordB,
        Look { behind: bool, neg: bool, node: Box<Node>, minw: usize, maxw: usize, has_groups: bool },
        BackRef(usize),
    }

    fn is_word(c: u16) -> bool {
        c < 128 && ((c as u8).is_ascii_alphanumeric() || c == b'_' as u16)
    }

    fn width(n: &Node) -> (usize, usize) {
        const BIG: usize = usize::MAX;
        match n {
            Node::Empty | Node::Bol | Node::Eol | Node::WordB | Node::NotWordB | Node::Look { .. } => (0, 0),
            Node::Lit(v) => (v.len(), v.len()),
            Node::Any | Node::Set(_) => (1, 1),
            Node::Seq(v) => v.iter().fold((0, 0), |(a, b), x| {
                let (c, d) = width(x);
                (a.saturating_add(c), b.saturating_add(d))
            }),
            Node::Alt(v, _) => v.iter().fold((BIG, 0), |(a, b), x| {
                let (c, d) = width(x);
                (a.min(c), b.max(d))
            }),
            Node::Group(_, n) => width(n),
            Node::Repeat { node, min, max, .. } => {
                let (a, b) = width(node);
                let lo = a.saturating_mul(*min as usize);
                let hi = if *max == INF { if b == 0 { 0 } else { BIG } } else { b.saturating_mul(*max as usize) };
                (lo, hi)
            }
            Node::BackRef(_) => (0, BIG),
        }
    }

    fn has_groups(n: &Node) -> bool {
        match n {
            Node::Group(..) => true,
            Node::Seq(v) | Node::Alt(v, _) => v.iter().any(has_groups),
            Node::Repeat { node, .. } => has_groups(node),
            Node::Look { node, .. } => has_groups(node),
            _ => false,
        }
    }

    const WS: &[(u16, u16)] = &[
        (9, 13),
        (32, 32),
        (0xa0, 0xa0),
        (0x1680, 0x1680),
        (0x2000, 0x200a),
        (0x2028, 0x2029),
        (0x202f, 0x202f),
        (0x205f, 0x205f),
        (0x3000, 0x3000),
        (0xfeff, 0xfeff),
    ];
    const WORD: &[(u16, u16)] = &[(48, 57), (65, 90), (95, 95), (97, 122)];
    const DIGIT: &[(u16, u16)] = &[(48, 57)];

    fn complement(r: &[(u16, u16)]) -> Vec<(u16, u16)> {
        let mut v = r.to_vec();
        v.sort();
        let mut out = Vec::new();
        let mut next: u32 = 0;
        for (a, b) in v {
            if (a as u32) > next {
                out.push((next as u16, a - 1));
            }
            next = next.max(b as u32 + 1);
        }
        if next <= 0xFFFF {
            out.push((next as u16, 0xFFFF));
        }
        out
    }

    struct Parser {
        s: Vec<char>,
        i: usize,
        icase: bool,
        groups: usize,
        total: usize,
    }

    enum CAtom {
        One(u16),
        Many(Vec<(u16, u16)>),
    }

    impl Parser {
        fn peek(&self) -> Option<char> {
            self.s.get(self.i).copied()
        }
        fn eat(&mut self, c: char) -> bool {
            if self.peek() == Some(c) {
                self.i += 1;
                true
            } else {
                false
            }
        }
        fn starts(&self, t: &str) -> bool {
            t.chars().enumerate().all(|(k, c)| self.s.get(self.i + k) == Some(&c))
        }

        fn disjunction(&mut self) -> Node {
            let mut alts = vec![self.alternative()];
            while self.eat('|') {
                alts.push(self.alternative());
            }
            if alts.len() == 1 {
                alts.pop().unwrap()
            } else {
                let firsts = alts.iter().map(|a| first_of(a, self.icase)).collect();
                Node::Alt(alts, firsts)
            }
        }

        fn alternative(&mut self) -> Node {
            let mut terms: Vec<Node> = Vec::new();
            while let Some(c) = self.peek() {
                if c == '|' || c == ')' {
                    break;
                }
                let t = self.term();
                match (terms.last_mut(), t) {
                    (Some(Node::Lit(a)), Node::Lit(b)) => a.extend(b),
                    (_, t) => terms.push(t),
                }
            }
            match terms.len() {
                0 => Node::Empty,
                1 => terms.pop().unwrap(),
                _ => Node::Seq(terms),
            }
        }

        fn term(&mut self) -> Node {
            let c = self.peek().unwrap();
            let glo = self.groups;
            let atom = match c {
                '^' => {
                    self.i += 1;
                    return Node::Bol;
                }
                '$' => {
                    self.i += 1;
                    return Node::Eol;
                }
                '(' => {
                    if self.starts("(?=") || self.starts("(?!") {
                        let neg = self.s[self.i + 2] == '!';
                        self.i += 3;
                        let n = self.disjunction();
                        assert!(self.eat(')'), "unterminated lookahead");
                        let hg = has_groups(&n);
                        return Node::Look { behind: false, neg, node: Box::new(n), minw: 0, maxw: 0, has_groups: hg };
                    }
                    if self.starts("(?<=") || self.starts("(?<!") {
                        let neg = self.s[self.i + 3] == '!';
                        self.i += 4;
                        let n = self.disjunction();
                        assert!(self.eat(')'), "unterminated lookbehind");
                        let (minw, maxw) = width(&n);
                        let hg = has_groups(&n);
                        return Node::Look { behind: true, neg, node: Box::new(n), minw, maxw, has_groups: hg };
                    }
                    if self.starts("(?:") {
                        self.i += 3;
                        let n = self.disjunction();
                        assert!(self.eat(')'), "unterminated group");
                        n
                    } else {
                        self.i += 1;
                        self.groups += 1;
                        let idx = self.groups;
                        let n = self.disjunction();
                        assert!(self.eat(')'), "unterminated group");
                        Node::Group(idx, Box::new(n))
                    }
                }
                '[' => self.class(),
                '.' => {
                    self.i += 1;
                    Node::Any
                }
                '\\' => {
                    match self.s.get(self.i + 1) {
                        Some('b') => {
                            self.i += 2;
                            return Node::WordB;
                        }
                        Some('B') => {
                            self.i += 2;
                            return Node::NotWordB;
                        }
                        _ => {}
                    }
                    self.escape_atom()
                }
                '*' | '+' | '?' => panic!("nothing to repeat"),
                _ => {
                    self.i += 1;
                    Node::Lit(vec![c as u32 as u16])
                }
            };
            self.quantify(atom, glo)
        }

        fn quantify(&mut self, atom: Node, glo: usize) -> Node {
            let (min, max) = match self.peek() {
                Some('*') => {
                    self.i += 1;
                    (0, INF)
                }
                Some('+') => {
                    self.i += 1;
                    (1, INF)
                }
                Some('?') => {
                    self.i += 1;
                    (0, 1)
                }
                Some('{') => match self.braces() {
                    Some(r) => r,
                    None => return atom,
                },
                _ => return atom,
            };
            let greedy = !self.eat('?');
            let ghi = self.groups;
            // A multi-unit literal quantifier applies to its last unit only; literals are merged
            // after quantifiers are parsed, so an atom here is always a single term.
            Node::Repeat { node: Box::new(atom), min, max, greedy, glo, ghi }
        }

        fn braces(&mut self) -> Option<(u32, u32)> {
            let save = self.i;
            self.i += 1;
            let num = |p: &mut Parser| -> Option<u32> {
                let st = p.i;
                while matches!(p.peek(), Some('0'..='9')) {
                    p.i += 1;
                }
                if p.i == st {
                    return None;
                }
                let t: String = p.s[st..p.i].iter().collect();
                Some(t.parse::<u64>().ok()?.min(u32::MAX as u64 - 1) as u32)
            };
            let r = (|| {
                let lo = num(self)?;
                let hi = if self.eat(',') {
                    if self.peek() == Some('}') { INF } else { num(self)? }
                } else {
                    lo
                };
                if !self.eat('}') {
                    return None;
                }
                Some((lo, hi))
            })();
            if r.is_none() {
                self.i = save;
            }
            r
        }

        fn hex(&mut self, n: usize) -> Option<u16> {
            if self.i + n > self.s.len() {
                return None;
            }
            let t: String = self.s[self.i..self.i + n].iter().collect();
            let v = u16::from_str_radix(&t, 16).ok()?;
            self.i += n;
            Some(v)
        }

        fn escape_atom(&mut self) -> Node {
            self.i += 1;
            let c = self.peek().expect("trailing backslash");
            if let Some(r) = self.class_escape_set(c) {
                self.i += 1;
                return Node::Set(Set::new(r, false, self.icase));
            }
            if c.is_ascii_digit() && c != '0' {
                let st = self.i;
                while matches!(self.peek(), Some('0'..='9')) {
                    self.i += 1;
                }
                let t: String = self.s[st..self.i].iter().collect();
                let n: usize = t.parse().unwrap();
                if n <= self.total {
                    return Node::BackRef(n);
                }
                panic!("legacy octal escapes are not supported");
            }
            Node::Lit(vec![self.char_escape()])
        }

        fn class_escape_set(&self, c: char) -> Option<Vec<(u16, u16)>> {
            match c {
                'd' => Some(DIGIT.to_vec()),
                'D' => Some(complement(DIGIT)),
                'w' => Some(WORD.to_vec()),
                'W' => Some(complement(WORD)),
                's' => Some(WS.to_vec()),
                'S' => Some(complement(WS)),
                _ => None,
            }
        }

        fn char_escape(&mut self) -> u16 {
            let c = self.peek().unwrap();
            self.i += 1;
            match c {
                'n' => 10,
                'r' => 13,
                't' => 9,
                'v' => 11,
                'f' => 12,
                '0' => 0,
                'x' => match self.hex(2) {
                    Some(v) => v,
                    None => b'x' as u16,
                },
                'u' => match self.hex(4) {
                    Some(v) => v,
                    None => b'u' as u16,
                },
                'c' => match self.peek() {
                    Some(l) if l.is_ascii_alphabetic() => {
                        self.i += 1;
                        (l as u16) % 32
                    }
                    _ => b'\\' as u16,
                },
                c => c as u32 as u16,
            }
        }

        fn class_atom(&mut self) -> CAtom {
            let c = self.peek().expect("unterminated class");
            self.i += 1;
            if c != '\\' {
                return CAtom::One(c as u32 as u16);
            }
            let e = self.peek().expect("trailing backslash");
            if let Some(r) = self.class_escape_set(e) {
                self.i += 1;
                return CAtom::Many(r);
            }
            if e == 'b' {
                self.i += 1;
                return CAtom::One(8);
            }
            CAtom::One(self.char_escape())
        }

        fn class(&mut self) -> Node {
            self.i += 1;
            let neg = self.eat('^');
            let mut ranges: Vec<(u16, u16)> = Vec::new();
            loop {
                match self.peek() {
                    None => panic!("unterminated class"),
                    Some(']') => {
                        self.i += 1;
                        break;
                    }
                    _ => {}
                }
                let a = self.class_atom();
                if self.peek() == Some('-') && self.s.get(self.i + 1).is_some_and(|&c| c != ']') {
                    let save = self.i;
                    self.i += 1;
                    let b = self.class_atom();
                    match (&a, &b) {
                        (CAtom::One(x), CAtom::One(y)) => {
                            assert!(x <= y, "range out of order");
                            ranges.push((*x, *y));
                            continue;
                        }
                        _ => {
                            self.i = save;
                        }
                    }
                }
                match a {
                    CAtom::One(x) => ranges.push((x, x)),
                    CAtom::Many(m) => ranges.extend(m),
                }
            }
            if ranges.is_empty() && neg {
                return Node::Set(Set::new(vec![], true, false));
            }
            Node::Set(Set::new(ranges, neg, self.icase))
        }
    }

    struct First {
        ascii: u128,
        hi: bool,
        usable: bool,
    }

    fn first_of(n: &Node, icase: bool) -> (u128, bool, bool) {
        // (ascii bitmap, may start with non-ASCII, nullable)
        match n {
            Node::Empty | Node::Bol | Node::Eol | Node::WordB | Node::NotWordB | Node::Look { .. } => (0, false, true),
            Node::Lit(v) => {
                let c = v[0];
                if c < 128 {
                    let mut m = 1u128 << c;
                    if icase && (c as u8).is_ascii_alphabetic() {
                        m |= 1u128 << (c ^ 0x20);
                    }
                    (m, icase && c >= 128, false)
                } else {
                    (0, true, false)
                }
            }
            Node::Any => (!0u128 & !((1u128 << 10) | (1u128 << 13)), true, false),
            Node::Set(s) => {
                let mut m = 0u128;
                for c in 0u16..128 {
                    if s.matches(c) {
                        m |= 1u128 << c;
                    }
                }
                (m, true, false)
            }
            Node::Seq(v) => {
                let mut acc = (0u128, false);
                for x in v {
                    let (m, h, nl) = first_of(x, icase);
                    acc.0 |= m;
                    acc.1 |= h;
                    if !nl {
                        return (acc.0, acc.1, false);
                    }
                }
                (acc.0, acc.1, true)
            }
            Node::Alt(v, _) => {
                let mut acc = (0u128, false, false);
                for x in v {
                    let (m, h, nl) = first_of(x, icase);
                    acc.0 |= m;
                    acc.1 |= h;
                    acc.2 |= nl;
                }
                acc
            }
            Node::Group(_, n) => first_of(n, icase),
            Node::Repeat { node, min, .. } => {
                let (m, h, nl) = first_of(node, icase);
                (m, h, nl || *min == 0)
            }
            Node::BackRef(_) => (!0u128, true, true),
        }
    }

    pub struct Re {
        node: Node,
        ngroups: usize,
        icase: bool,
        first: First,
    }

    impl std::fmt::Debug for Re {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "Re(groups={})", self.ngroups)
        }
    }

    pub type Caps = Vec<usize>;

    pub fn cap(c: &[usize], i: usize) -> Option<(usize, usize)> {
        let (a, b) = (c[2 * i], c[2 * i + 1]);
        if a == UNSET { None } else { Some((a, b)) }
    }

    impl Re {
        pub fn new(src: &str, flags: &str) -> Re {
            let chars: Vec<char> = src.chars().collect();
            let total = count_groups(&chars);
            let icase = flags.contains('i');
            let mut p = Parser { s: chars, i: 0, icase, groups: 0, total };
            let node = p.disjunction();
            assert!(p.i == p.s.len(), "unmatched ) in {src}");
            let (m, h, nl) = first_of(&node, icase);
            Re { node, ngroups: p.groups, icase, first: First { ascii: m, hi: h, usable: !nl } }
        }

        pub fn exec_from(&self, h: &[u16], from: usize) -> Option<Caps> {
            self.search(h, from, false)
        }

        pub fn match_at(&self, h: &[u16], pos: usize) -> Option<usize> {
            self.search(h, pos, true).map(|c| c[1])
        }

        pub fn test(&self, h: &[u16]) -> bool {
            self.search(h, 0, false).is_some()
        }

        fn search(&self, h: &[u16], from: usize, sticky: bool) -> Option<Caps> {
            if from > h.len() {
                return None;
            }
            let mut i = from;
            let mut st = St { h, caps: vec![UNSET; 2 * (self.ngroups + 1)], icase: self.icase };
            loop {
                if !sticky && self.first.usable {
                    while i < h.len() {
                        let c = h[i];
                        let ok = if c < 128 { (self.first.ascii >> c) & 1 == 1 } else { self.first.hi };
                        if ok {
                            break;
                        }
                        i += 1;
                    }
                    if i >= h.len() {
                        return None;
                    }
                }
                st.caps.fill(UNSET);
                let mut end = UNSET;
                if st.m(&self.node, i, &mut |_, p| {
                    end = p;
                    true
                }) {
                    st.caps[0] = i;
                    st.caps[1] = end;
                    return Some(std::mem::take(&mut st.caps));
                }
                if sticky || i >= h.len() {
                    return None;
                }
                i += 1;
            }
        }
    }

    fn count_groups(s: &[char]) -> usize {
        let mut n = 0;
        let mut i = 0;
        let mut in_class = false;
        while i < s.len() {
            match s[i] {
                '\\' => i += 1,
                '[' if !in_class => in_class = true,
                ']' if in_class => in_class = false,
                '(' if !in_class => {
                    if s.get(i + 1) != Some(&'?') {
                        n += 1;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        n
    }

    type K<'k, 'h> = &'k mut dyn FnMut(&mut St<'h>, usize) -> bool;

    struct St<'h> {
        h: &'h [u16],
        caps: Vec<usize>,
        icase: bool,
    }

    impl<'h> St<'h> {
        #[inline]
        fn one(&self, n: &Node, pos: usize) -> bool {
            let c = self.h[pos];
            match n {
                Node::Lit(v) => {
                    if self.icase {
                        eqi(v[0], c)
                    } else {
                        v[0] == c
                    }
                }
                Node::Any => !matches!(c, 10 | 13 | 0x2028 | 0x2029),
                Node::Set(s) => s.matches(c),
                _ => false,
            }
        }

        fn m(&mut self, n: &Node, pos: usize, k: K<'_, 'h>) -> bool {
            match n {
                Node::Empty => k(self, pos),
                Node::Lit(v) => {
                    let end = pos + v.len();
                    if end > self.h.len() {
                        return false;
                    }
                    let ok = if self.icase {
                        let mut k2 = 0;
                        while k2 < v.len() && eqi(v[k2], self.h[pos + k2]) {
                            k2 += 1;
                        }
                        k2 == v.len()
                    } else {
                        self.h[pos..end] == v[..]
                    };
                    ok && k(self, end)
                }
                Node::Any | Node::Set(_) => pos < self.h.len() && self.one(n, pos) && k(self, pos + 1),
                Node::Seq(v) => self.seq(v, pos, k),
                Node::Alt(v, firsts) => {
                    let c = self.h.get(pos).copied();
                    for (a, f) in v.iter().zip(firsts) {
                        if !f.2 {
                            match c {
                                None => continue,
                                Some(c) if c < 128 => {
                                    if (f.0 >> c) & 1 == 0 {
                                        continue;
                                    }
                                }
                                Some(_) => {
                                    if !f.1 {
                                        continue;
                                    }
                                }
                            }
                        }
                        if self.m(a, pos, &mut *k) {
                            return true;
                        }
                    }
                    false
                }
                Node::Group(i, inner) => {
                    let i = *i;
                    self.m(inner, pos, &mut |s: &mut St<'h>, p| {
                        let old = (s.caps[2 * i], s.caps[2 * i + 1]);
                        s.caps[2 * i] = pos;
                        s.caps[2 * i + 1] = p;
                        if k(s, p) {
                            true
                        } else {
                            s.caps[2 * i] = old.0;
                            s.caps[2 * i + 1] = old.1;
                            false
                        }
                    })
                }
                Node::Repeat { node, min, max, greedy, glo, ghi } => {
                    if matches!(**node, Node::Any | Node::Set(_)) || matches!(&**node, Node::Lit(v) if v.len() == 1) {
                        return self.rep_single(node, *min, *max, *greedy, pos, k);
                    }
                    self.rep(node, *min, *max, *greedy, *glo, *ghi, pos, k)
                }
                Node::Bol => pos == 0 && k(self, pos),
                Node::Eol => pos == self.h.len() && k(self, pos),
                Node::WordB | Node::NotWordB => {
                    let a = pos > 0 && is_word(self.h[pos - 1]);
                    let b = pos < self.h.len() && is_word(self.h[pos]);
                    ((a != b) == matches!(n, Node::WordB)) && k(self, pos)
                }
                Node::Look { behind, neg, node, minw, maxw, has_groups } => {
                    let saved = if *has_groups { Some(self.caps.clone()) } else { None };
                    let ok = if !*behind {
                        self.m(node, pos, &mut |_, _| true)
                    } else {
                        let hi = (*maxw).min(pos);
                        let mut found = false;
                        let mut w = *minw;
                        while w <= hi {
                            if self.m(node, pos - w, &mut |_, p| p == pos) {
                                found = true;
                                break;
                            }
                            w += 1;
                        }
                        found
                    };
                    if *neg {
                        if ok {
                            if let Some(c) = saved {
                                self.caps = c;
                            }
                            false
                        } else {
                            k(self, pos)
                        }
                    } else if ok {
                        if k(self, pos) {
                            true
                        } else {
                            if let Some(c) = saved {
                                self.caps = c;
                            }
                            false
                        }
                    } else {
                        false
                    }
                }
                Node::BackRef(i) => match cap(&self.caps, *i) {
                    None => k(self, pos),
                    Some((a, b)) => {
                        let len = b - a;
                        if pos + len > self.h.len() {
                            return false;
                        }
                        let ok = (0..len).all(|j| {
                            let (x, y) = (self.h[a + j], self.h[pos + j]);
                            if self.icase { eqi(x, y) } else { x == y }
                        });
                        ok && k(self, pos + len)
                    }
                },
            }
        }

        fn seq(&mut self, v: &[Node], pos: usize, k: K<'_, 'h>) -> bool {
            match v.split_first() {
                None => k(self, pos),
                Some((f, rest)) if rest.is_empty() => self.m(f, pos, k),
                Some((f, rest)) => self.m(f, pos, &mut |s: &mut St<'h>, p| s.seq(rest, p, &mut *k)),
            }
        }

        fn rep_single(&mut self, node: &Node, min: u32, max: u32, greedy: bool, pos: usize, k: K<'_, 'h>) -> bool {
            let len = self.h.len();
            let limit = if max == INF { len - pos } else { (max as usize).min(len - pos) };
            if greedy {
                let mut n = 0;
                while n < limit && self.one(node, pos + n) {
                    n += 1;
                }
                if n < min as usize {
                    return false;
                }
                loop {
                    if k(self, pos + n) {
                        return true;
                    }
                    if n == min as usize {
                        return false;
                    }
                    n -= 1;
                }
            } else {
                let mut n = 0;
                while n < min as usize {
                    if n >= limit || !self.one(node, pos + n) {
                        return false;
                    }
                    n += 1;
                }
                loop {
                    if k(self, pos + n) {
                        return true;
                    }
                    if n >= limit || !self.one(node, pos + n) {
                        return false;
                    }
                    n += 1;
                }
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn rep(&mut self, node: &Node, min: u32, max: u32, greedy: bool, glo: usize, ghi: usize, pos: usize, k: K<'_, 'h>) -> bool {
            if max == 0 {
                return k(self, pos);
            }
            if min > 0 {
                return self.rep_body(node, min, max, greedy, glo, ghi, pos, k);
            }
            if greedy {
                if self.rep_body(node, min, max, greedy, glo, ghi, pos, &mut *k) {
                    return true;
                }
                k(self, pos)
            } else {
                if k(self, pos) {
                    return true;
                }
                self.rep_body(node, min, max, greedy, glo, ghi, pos, k)
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn rep_body(&mut self, node: &Node, min: u32, max: u32, greedy: bool, glo: usize, ghi: usize, pos: usize, k: K<'_, 'h>) -> bool {
            let saved: Vec<usize> = if ghi > glo { self.caps[2 * (glo + 1)..2 * (ghi + 1)].to_vec() } else { Vec::new() };
            if ghi > glo {
                for c in &mut self.caps[2 * (glo + 1)..2 * (ghi + 1)] {
                    *c = UNSET;
                }
            }
            let r = self.m(node, pos, &mut |s: &mut St<'h>, p| {
                if min == 0 && p == pos {
                    return false;
                }
                let nmax = if max == INF { INF } else { max - 1 };
                s.rep(node, min.saturating_sub(1), nmax, greedy, glo, ghi, p, &mut *k)
            });
            if !r && ghi > glo {
                self.caps[2 * (glo + 1)..2 * (ghi + 1)].copy_from_slice(&saved);
            }
            r
        }
    }
}

use jsre::{cap, Caps, Re};

fn slice(h: &[u16], a: usize, b: usize) -> &[u16] {
    let a = a.min(h.len());
    let b = b.min(h.len());
    if a >= b { &[] } else { &h[a..b] }
}

fn slice_i(h: &[u16], a: i64, b: i64) -> &[u16] {
    let len = h.len() as i64;
    let f = |x: i64| if x < 0 { (len + x).max(0) } else { x.min(len) };
    let (a, b) = (f(a), f(b));
    if a >= b { &[] } else { &h[a as usize..b as usize] }
}

fn index_of(h: &[u16], n: &[u16], from: usize) -> Option<usize> {
    let from = from.min(h.len());
    if n.is_empty() {
        return Some(from);
    }
    if n.len() > h.len() {
        return None;
    }
    (from..=h.len() - n.len()).find(|&i| h[i..i + n.len()] == *n)
}

fn index_of_unit(h: &[u16], c: u16, from: usize) -> Option<usize> {
    if from >= h.len() {
        return None;
    }
    h[from..].iter().position(|&x| x == c).map(|p| p + from)
}

fn last_index_of(h: &[u16], n: &[u16]) -> Option<usize> {
    if n.len() > h.len() {
        return None;
    }
    (0..=h.len() - n.len()).rev().find(|&i| h[i..i + n.len()] == *n)
}

fn last_index_of_unit(h: &[u16], c: u16, from: i64) -> Option<usize> {
    if h.is_empty() {
        return None;
    }
    let from = from.max(0).min(h.len() as i64 - 1) as usize;
    (0..=from).rev().find(|&i| h[i] == c)
}

fn includes(h: &[u16], n: &[u16]) -> bool {
    index_of(h, n, 0).is_some()
}

fn concat(parts: &[&[u16]]) -> S {
    let mut v = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
    for p in parts {
        v.extend_from_slice(p);
    }
    v
}

struct Rx {
    ot: Re,
    slash: Re,
    dt: Re,
    vt: Re,
    zt: Re,
    qmark: Re,
    nt: Re,
    at: Re,
    p40: Re,
    ze: Re,
    colon_pct: Re,
    delims: Re,
    ht: Re,
    lt: Re,
    stops: Re,
    d_el: Re,
    he: Re,
    kt: Re,
    ut: Re,
    mt: Re,
    pt: Re,
    quote_g: Re,
    pct_run: Re,
    pk_begin_loose: Re,
    pk_end_loose: Re,
    pk_begin: Re,
    pk_end: Re,
    pk_inner: Re,
    redacted_i: Re,
    dash_test: Re,
    hex64: Re,
    ft: Re,
}

static RX: LazyLock<Rx> = LazyLock::new(|| {
    Rx {
        ot: Re::new(r"\s", "g"),
        slash: Re::new(r"\/", "g"),
        dt: Re::new(r"(?:@|%40)(?:\[|%5B)", "gi"),
        vt: Re::new(r"\]|%5D", "gi"),
        zt: Re::new(r"[;|&\n]", "g"),
        qmark: Re::new(r"[/?#]", "g"),
        nt: Re::new(r"[,;|&]", "g"),
        at: Re::new(r"@", "g"),
        p40: Re::new(r"%40", "gi"),
        ze: Re::new(r"\[REDACTED|\*\*\*:\*\*\*", "g"),
        colon_pct: Re::new(r"[:%]", "g"),
        delims: Re::new(r#"["'`,;|&<>{}()]"#, "g"),
        ht: Re::new(r#"[\s"'`]"#, "g"),
        lt: Re::new(r"[\n\r\u2028\u2029]", "g"),
        stops: Re::new(r#"[\s"'>}|,;&`)\]]"#, "g"),
        d_el: Re::new(r"(?:^|[^A-Za-z0-9+.-])(?:https?|wss?|ftps?)$", "i"),
        he: Re::new(r"(?:^|[^A-Za-z0-9+.-])(?:ssh|git|git\+ssh|ssh\+git)$", "i"),
        kt: Re::new(r"^(?:\[|%5B)", "i"),
        ut: Re::new(r"(?:^|[^A-Za-z0-9+.-])[A-Za-z][A-Za-z0-9+.-]{0,31}$", ""),
        mt: Re::new(r#"["'`|,;&<>()[\]\\@/?#]|%40|%5B"#, "i"),
        pt: Re::new(r#"["'`]"#, ""),
        quote_g: Re::new(r#"["'`]"#, "g"),
        pct_run: Re::new(r"(?:%(?!00)[0-9A-Fa-f]{2})+", "g"),
        pk_begin_loose: Re::new(r"(?:-----BEGIN[ A-Z0-9_-]{0,100}?|\[REDACTED(?:-[A-Z]{1,20})?\](?:-{1,4}BEGIN)?([ A-Z0-9_-]{0,100}?))PRIVATE KEY(?: BLOCK)?-----", "gi"),
        pk_end_loose: Re::new(r"(?:-----END[ A-Z0-9_-]{0,100}?|\[REDACTED(?:-[A-Z]{1,20})?\](?:-{1,4}END)?([ A-Z0-9_-]{0,100}?))PRIVATE KEY(?: BLOCK)?-----", "gi"),
        pk_begin: Re::new(r"-----BEGIN[ A-Z0-9_-]{0,100}?PRIVATE KEY(?: BLOCK)?-----", "gi"),
        pk_end: Re::new(r"-----END[ A-Z0-9_-]{0,100}?PRIVATE KEY(?: BLOCK)?-----", "gi"),
        pk_inner: Re::new(r"-----(?:BEGIN|END)[ A-Z0-9_-]{0,100}?PRIVATE KEY(?: BLOCK)?-----", "gi"),
        redacted_i: Re::new(r"\[REDACTED", "i"),
        dash_test: Re::new(r"^-|--", ""),
        hex64: Re::new(r"(?<![0-9a-f])[0-9a-f]{64}(?![0-9a-f])", "g"),
        ft: Re::new(r#"\\["']"#, ""),
    }
});

fn rx() -> &'static Rx {
    &RX
}

fn exec_g(re: &Re, h: &[u16], last: &mut usize) -> Option<Caps> {
    match re.exec_from(h, *last) {
        Some(c) => {
            *last = c[1];
            Some(c)
        }
        None => {
            *last = 0;
            None
        }
    }
}

fn match_all(re: &Re, h: &[u16]) -> Vec<Caps> {
    let mut out = Vec::new();
    let mut last = 0usize;
    while let Some(c) = re.exec_from(h, last) {
        last = if c[1] == c[0] { c[1] + 1 } else { c[1] };
        out.push(c);
        if last > h.len() {
            break;
        }
    }
    out
}

fn replace_all(re: &Re, h: &[u16], f: impl Fn(&[u16], Option<&[u16]>) -> S) -> S {
    let ms = match_all(re, h);
    if ms.is_empty() {
        return h.to_vec();
    }
    let mut out = Vec::with_capacity(h.len());
    let mut pos = 0usize;
    for c in &ms {
        out.extend_from_slice(&h[pos..c[0]]);
        let g1 = if c.len() > 2 { cap(c, 1).map(|(a, b)| &h[a..b]) } else { None };
        out.extend(f(&h[c[0]..c[1]], g1));
        pos = c[1];
    }
    out.extend_from_slice(&h[pos..]);
    out
}

struct Fc<'a> {
    h: &'a [u16],
    re: &'a Re,
    n: i64,
    s: Option<Caps>,
}

impl<'a> Fc<'a> {
    fn new(h: &'a [u16], re: &'a Re) -> Self {
        Fc { h, re, n: -1, s: None }
    }
    fn get(&mut self, r: usize) -> Option<&Caps> {
        if self.n == -1 || (r as i64) < self.n || self.s.as_ref().is_some_and(|m| r > m[0]) {
            self.s = self.re.exec_from(self.h, r);
            self.n = r as i64;
        }
        self.s.as_ref()
    }
    fn idx(&mut self, r: usize) -> usize {
        let len = self.h.len();
        self.get(r).map(|m| m[0]).unwrap_or(len)
    }
}

struct Occ<'a> {
    h: &'a [u16],
    pat: S,
    pos: Vec<usize>,
    i: usize,
}

impl<'a> Occ<'a> {
    fn new(h: &'a [u16], encoded: bool) -> Self {
        Occ { h, pat: u16s(if encoded { "%40" } else { "@" }), pos: Vec::new(), i: 0 }
    }
    fn at(&mut self, o: usize, c: usize) -> i64 {
        let a = c.min(self.h.len()) as i64 - self.pat.len() as i64;
        while (self.i as i64) <= a {
            match index_of(self.h, &self.pat, self.i) {
                None => {
                    self.i = self.h.len();
                    break;
                }
                Some(p) => {
                    self.pos.push(p);
                    self.i = p + 1;
                }
            }
        }
        let k = self.pos.partition_point(|&p| (p as i64) <= a);
        let g = if k == 0 { -1 } else { self.pos[k - 1] as i64 };
        if g >= o as i64 { g } else { -1 }
    }
}

#[derive(Clone)]
struct Tracked {
    text: S,
    origin: Vec<i32>,
}

fn g_track(e: &[u16]) -> Tracked {
    Tracked { text: e.to_vec(), origin: (0..e.len() as i32).collect() }
}

fn f_replace(e: Tracked, t: &[(usize, usize, S)]) -> Tracked {
    if t.is_empty() {
        return e;
    }
    let mut text = Vec::with_capacity(e.text.len());
    let mut origin = Vec::with_capacity(e.text.len());
    let mut c = 0usize;
    for (l, u, g) in t {
        let l = (*l).min(e.text.len());
        let c0 = c.min(l);
        text.extend_from_slice(&e.text[c0..l]);
        origin.extend_from_slice(&e.origin[c0..l]);
        text.extend_from_slice(g);
        origin.extend(std::iter::repeat_n(-1, g.len()));
        c = *u;
    }
    let c = c.min(e.text.len());
    text.extend_from_slice(&e.text[c..]);
    origin.extend_from_slice(&e.origin[c..]);
    Tracked { text, origin }
}

fn ue(e: &Tracked, a: usize, b: usize) -> Tracked {
    Tracked { text: slice(&e.text, a, b).to_vec(), origin: e.origin[a.min(e.origin.len())..b.min(e.origin.len()).max(a.min(e.origin.len()))].to_vec() }
}

fn le(e: Tracked, re: &Re) -> Tracked {
    let mut s = Vec::new();
    for r in match_all(re, &e.text) {
        let (keep, keep_end) = an(&e.text, &r);
        let l = r[1] - r[0];
        let u = keep.min(l);
        let g = keep_end.min(l - u);
        s.push((r[0] + u, r[0] + l - g, u16s(REDACTED)));
    }
    f_replace(e, &s)
}

fn an(text: &[u16], r: &[usize]) -> (usize, usize) {
    let Some((a, b)) = (if r.len() > 2 { cap(r, 1) } else { None }) else {
        return (0, 0);
    };
    let t = &text[a..b];
    let q = if t.len() >= 2 && (t[0] == b'"' as u16 || t[0] == b'\'' as u16) && t[t.len() - 1] == t[0] { 1 } else { 0 };
    let whole = &text[r[0]..r[1]];
    let s = last_index_of(whole, t).unwrap_or(0);
    (s + q, whole.len() - s - t.len() + q)
}

fn x_repl(whole: &[u16], g1: Option<&[u16]>) -> S {
    let Some(t) = g1 else {
        return u16s(REDACTED);
    };
    let q: &[u16] = if t.len() >= 2 && (t[0] == b'"' as u16 || t[0] == b'\'' as u16) && t[t.len() - 1] == t[0] { &t[..1] } else { &[] };
    let s = last_index_of(whole, t).unwrap_or(0);
    concat(&[&whole[..s], q, &u16s(REDACTED), q, &whole[(s + t.len()).min(whole.len())..]])
}

fn o_apply(e: Tracked, t: &[(usize, usize)]) -> Tracked {
    let n = &e.text;
    let s = &e.origin;
    let mut r: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    let mut o = 0usize;
    while o < n.len() {
        let c = s[o];
        while i < t.len() && (t[i].1 as i64) <= c as i64 {
            i += 1;
        }
        let a = t.get(i);
        let skip = match a {
            None => true,
            Some(a) => c < 0 || (c as i64) < a.0 as i64,
        };
        if skip {
            o += 1;
            continue;
        }
        let a = a.unwrap();
        let mut l = o;
        while l > 0 && s[l - 1] < 0 {
            l -= 1;
        }
        while o < n.len() && (s[o] < 0 || ((s[o] as i64) >= a.0 as i64 && (s[o] as i64) < a.1 as i64)) {
            o += 1;
        }
        match r.last_mut() {
            Some(u) if u.1 >= l => u.1 = o,
            _ => r.push((l, o)),
        }
    }
    let rr: Vec<(usize, usize, S)> = r.into_iter().map(|(a, b)| (a, b, u16s(REDACTED))).collect();
    f_replace(e, &rr)
}

const Q: &str = r"api[_-]?key|secret|token|password|passwd|credential|bearer|authorization|auth[_-]?header|memory[_-]?request[_-]?mac|cookie|session[_-]?(?:id|key)|connection[_-]?string|(?:private|ssh|encryption|signing|access|deploy|master|license)[_-]?key|client[_-]?secret";
const EE_AUTH: &str = "Bearer|Basic";
const YE_CLOUD: &str = "AWS|GOOGLE|GCP|GCLOUD|AZURE";
const YXE: &str = r"\u00ad\u034f\u061c\u115f\u1160\u17b4\u17b5\u180b-\u180f\u200b-\u200f\u202a-\u202e\u2060-\u206f\u2800\u3164\ufe00-\ufe0f\uffa0\ufff0-\ufffb\uDC00-\uDFFF\uDB40-\uDB43";
const YBI: &str = r"\u0600-\u0605\u06dd\u070f\u0890\u0891\u08e2";
const XE: &str = r"[^\s\u0085,;&}\])]+";
const JE: &str = r"(?![\w\[({$/+=~!@%^?\\-])";
const EE_NL: &str = r"\n\r\x0b\x0c\u0085\u2028\u2029";
const WS85: &str = r"[\s\u0085]";
const QE_SP: &str = r"[\s\u0085]*(?![\s\u0085])";
const QE_ESC: &str = r#"[^\s\u0085,;&})"'\\]+"#;
const NN: &str = r"[\w.-]{0,256}(?![\w.-])";
const BE: &str = r#"(?:[\x60'"\s;]|\\[nr]|$)"#;
const GE_NEEDS: &str = concat!("@|%40|", r"\[REDACTED|\*\*\*:\*\*\*");
const PK_NEEDS: &str = r"-----BEGIN|\[REDACTED";
const CLOUD_PREFIX: &str = r"(?:AWS|GOOGLE|GCP|GCLOUD|AZURE)_";
const SN: usize = 64;
const PN: usize = 10_000;

fn hft(e: &str, run: &str) -> String {
    let c: Vec<char> = e.chars().collect();
    let mut out = String::new();
    for i in 0..c.len() {
        out.push(c[i]);
        if (c[i].is_ascii_alphabetic() || c[i] == ')') && i + 1 < c.len() && (c[i + 1].is_ascii_alphabetic() || c[i + 1] == '(' || c[i + 1] == '[') {
            out.push_str(run);
        }
    }
    out.replace("[_-]?", &["(?:[_-]", run, ")?"].concat())
}

struct ZText {
    sensitive_key_word: String,
    auth_scheme: String,
    sensitive_assign: String,
    cloud_env_var: String,
    sensitive_assign_escaped: String,
    next_key: String,
    next_key_or_escaped: String,
    url_key_rules: [[String; 4]; 3],
}

fn z_text(run: &str, members: &str) -> ZText {
    let s = hft(Q, run);
    let r = ["[\\s\\u0085", members, "]"].concat();
    let i = ["(?:", &hft(EE_AUTH, run), ")", &if members.is_empty() { String::new() } else { ["[", members, "]*"].concat() }, r"[\s\u0085]+"].concat();
    let o = [
        "\"[^\"", EE_NL, "]*\"|'[^'", EE_NL, "]*'|\"[^\"]*\"", JE, "|'[^']*'", JE, r#"|[^\s-]{0,4}\[REDACTED\]['"`]?|"#, &i, r"(?:\[REDACTED\]|", XE, ")|", XE,
    ]
    .concat();
    let c = ["(?:", &s, ")", NN].concat();
    let a = [r"\b(?:", &hft(YE_CLOUD, run), ")", run, r"_\w+"].concat();
    let l = [r#"[^\s\u0085,;&}\])"']{0,64}?(?:"#, &c, "|", &a, ")"].concat();
    let tn = [r#"\\+(?:"[^""#, EE_NL, r#"]*(?<!\\)(?=\\+")|'[^'"#, EE_NL, r#"]*(?<!\\)(?=\\+'))"#].concat();
    let sensitive_assign = [&c, "(?:", run, r#"["'])?"#, &r, "*[=:]", QE_SP, "(", &o, ")"].concat();
    let cloud_env_var = [&a, &r, "*[=:]", WS85, "*(", &o, ")"].concat();
    let sensitive_assign_escaped =
        [&c, run, r#"\\+["']"#, &r, "*[=:]", QE_SP, "(", &tn, "|", &i, QE_ESC, "|", QE_ESC, r#"|\\+["'][^\s\u0085,;&})"'\\]*)"#].concat();
    let next_key = ["(?:", &i, ")?(?:[{[(]{0,8}(?:\"", &l, "\"|'", &l, "')|", &l, ")", &r, "*[=:]"].concat();
    let next_key_or_escaped = ["(?:", &i, ")?(?:[{[(]{0,8}(?:\"", &l, "\"|'", &l, r#"'|\\+""#, &l, r#"\\+"|\\+'"#, &l, r"\\+')|", &l, ")", &r, "*[=:]"].concat();
    let url_key_rules = [
        [["(?:", &s, ")"].concat(), r"[\w.-]".to_string(), [r#"["']?"#, WS85, "*[=:]", WS85, "*"].concat(), o.clone()],
        [[r"\b(?:", YE_CLOUD, r")_\w"].concat(), r"\w".to_string(), [WS85, "*[=:]", WS85, "*"].concat(), o.clone()],
        [[r"\b(?:", EE_AUTH, ")"].concat(), String::new(), [WS85, "+"].concat(), r"[A-Za-z0-9+/=._~-]{20,}".to_string()],
    ];
    ZText { sensitive_key_word: s, auth_scheme: i, sensitive_assign, cloud_env_var, sensitive_assign_escaped, next_key, next_key_or_escaped, url_key_rules }
}

fn run_and_members(with_invisibles: bool) -> (String, String) {
    if with_invisibles {
        (["[", YXE, YBI, r"\ufeff]*"].concat(), YXE.to_string())
    } else {
        (String::new(), String::new())
    }
}

struct KeyAssign {
    assign: Re,
    next_key: Re,
    value_ws: Re,
    skips_strays: bool,
}

struct UrlRule {
    word: Re,
    not_tail: Re,
    sep: Re,
    value: Re,
    has_tail: bool,
}

struct Variant {
    text: ZText,
    key_word: Re,
    url_rules: Vec<UrlRule>,
    empty: KeyAssign,
    escaped: KeyAssign,
    auth_scheme_re: Re,
    sensitive_assign_re: Re,
    cloud_env_re: Re,
    escaped_re: Re,
}

fn build_variant(with_invisibles: bool) -> Variant {
    let (run, members) = run_and_members(with_invisibles);
    let t = z_text(&run, &members);
    let url_rules = t
        .url_key_rules
        .iter()
        .map(|[word, tail, sep, value]| UrlRule {
            word: Re::new(word, "gi"),
            not_tail: Re::new(&["(?!", tail, ")[^]"].concat(), "gi"),
            sep: Re::new(sep, "iy"),
            value: Re::new(value, "iy"),
            has_tail: !tail.is_empty(),
        })
        .collect();
    let empty = KeyAssign {
        assign: Re::new(&[&t.sensitive_assign, "|", &t.cloud_env_var].concat(), "gi"),
        next_key: Re::new(&t.next_key, "iy"),
        value_ws: Re::new(&[r#"["']|"#, &t.auth_scheme].concat(), "iy"),
        skips_strays: false,
    };
    let escaped = KeyAssign {
        assign: Re::new(&[&t.sensitive_assign, "|", &t.cloud_env_var, "|", &t.sensitive_assign_escaped].concat(), "gi"),
        next_key: Re::new(&t.next_key_or_escaped, "iy"),
        value_ws: Re::new(&[r#"\\*["']|"#, &t.auth_scheme].concat(), "iy"),
        skips_strays: true,
    };
    Variant {
        key_word: Re::new(&t.sensitive_key_word, "i"),
        auth_scheme_re: Re::new(&[r"\b", &t.auth_scheme, r"([A-Za-z0-9+/=._~-]{20,})"].concat(), "i"),
        sensitive_assign_re: Re::new(&t.sensitive_assign, "i"),
        cloud_env_re: Re::new(&t.cloud_env_var, "i"),
        escaped_re: Re::new(&t.sensitive_assign_escaped, "i"),
        url_rules,
        empty,
        escaped,
        text: t,
    }
}

static VARIANTS: LazyLock<[Variant; 2]> = LazyLock::new(|| [build_variant(false), build_variant(true)]);

static EN_SOURCE: LazyLock<String> = LazyLock::new(|| [r"[\x00-\x7f\s\u0085][", YXE, YBI, r"\ufeff]"].concat());
static EN: LazyLock<Re> = LazyLock::new(|| Re::new(&EN_SOURCE, ""));

fn variant(h: &[u16]) -> &'static Variant {
    if EN.test(h) { &VARIANTS[1] } else { &VARIANTS[0] }
}

enum Src {
    Fixed(&'static str),
    AuthScheme,
    SensitiveAssign,
    CloudEnvVar,
    SensitiveAssignEscaped,
}

struct Rule {
    id: &'static str,
    needs: &'static str,
    needs_url: bool,
    src: Src,
    flags: &'static str,
    high: bool,
    run: Option<&'static str>,
    redact_only: bool,
    prefilter: Option<&'static str>,
}

const RULES: &[Rule] = &[
    Rule { id: "url-userinfo", needs: r#"@"#, needs_url: true, src: Src::Fixed(r#":\/\/((["'])[^/@\s]*\2(?=@)|(?:[^/@\s"'|,;&`]+(?=@))|[^/@\s"'|,;&`]*["'|,;&`][^/@\s]*@)@?"#), flags: "", high: false, run: None, redact_only: false, prefilter: None },
    Rule { id: "gcp-service-account", needs: r#"\.iam\.gserviceaccount\.com"#, needs_url: false, src: Src::Fixed(r#"\b([a-z0-9-]{1,64}@[a-z0-9-]+\.iam\.gserviceaccount\.com)\b"#), flags: "i", high: false, run: None, redact_only: false, prefilter: None },
    Rule { id: "loose-anthropic-key", needs: r#"sk-"#, needs_url: false, src: Src::Fixed(r#"\b(sk-ant-?[\w-]{10,})"#), flags: "", high: false, run: None, redact_only: false, prefilter: None },
    Rule { id: "http-auth-scheme", needs: r#"Bearer|Basic"#, needs_url: false, src: Src::AuthScheme, flags: "i", high: false, run: None, redact_only: false, prefilter: None },
    Rule { id: "loose-jwt", needs: r#"eyJ"#, needs_url: false, src: Src::Fixed(r#"(?<![A-Za-z0-9_-])(?=[A-Za-z0-9_-]+\.[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*\.[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*)(?:[A-Za-z0-9_-]*?-)??(eyJ[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*\.[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*\.[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*)"#), flags: "", high: false, run: None, redact_only: false, prefilter: Some(r#"eyJ"#) },
    Rule { id: "sensitive-assign", needs: r#"api[_-]?key|secret|token|password|passwd|credential|bearer|authorization|auth[_-]?header|memory[_-]?request[_-]?mac|cookie|session[_-]?(?:id|key)|connection[_-]?string|(?:private|ssh|encryption|signing|access|deploy|master|license)[_-]?key|client[_-]?secret"#, needs_url: false, src: Src::SensitiveAssign, flags: "i", high: false, run: None, redact_only: false, prefilter: None },
    Rule { id: "cloud-env-var", needs: r#"(?:AWS|GOOGLE|GCP|GCLOUD|AZURE)_"#, needs_url: false, src: Src::CloudEnvVar, flags: "i", high: false, run: None, redact_only: false, prefilter: None },
    Rule { id: "url-userinfo-tail", needs: r#"\[REDACTED\]"#, needs_url: false, src: Src::Fixed(r#":\/\/(\[REDACTED\](?!@|%40[^\s"'>}|,;&`)\]@/]*(?:[\s"'>}|,;&`)\]/]|$))[^\s"'>}|,;&`)\]]*?(?=[\s"'>}|,;&`)\]]|:\/\/|$))"#), flags: "", high: false, run: None, redact_only: false, prefilter: None },
    Rule { id: "url-userinfo-later-at", needs: r#"\[REDACTED\]"#, needs_url: false, src: Src::Fixed(r#":\/\/(\[REDACTED\]@(?:[^\s:/?#"'>}|,;&`)\]]|:(?!\/\/)){0,256})(?=@|%40)"#), flags: "", high: false, run: None, redact_only: false, prefilter: None },
    Rule { id: "url-userinfo-encoded", needs: r#"%40|\[REDACTED\]"#, needs_url: true, src: Src::Fixed(r#":\/\/((?:\[REDACTED\]@)?(?:(?:[^/?#@\s"',;&<>|)\]{}`[]*["'`<>{}[\]][^/?#@\s,;&|{}"'`<>[\]()]*(?=%40))|[^/?#@\s"',;&<>|)\]}`[]+(?=%40)|(?=[^/?#@\s"',;&<>|)\]}`[]*?(?:%|:[^/?#@\s"',;&<>|)\]}`[]))[^/?#@\s"',;&<>|)\]}`[]+(?=\[REDACTED\])))"#), flags: "", high: false, run: None, redact_only: false, prefilter: None },
    Rule { id: "masked-value-rest", needs: r#"\[REDACTED\]"#, needs_url: false, src: Src::Fixed(r#"\[REDACTED\](\][^\s"'>}|,;&`)\]]*)"#), flags: "", high: false, run: None, redact_only: false, prefilter: None },
    Rule { id: "anthropic-signed-key-rest", needs: r#"\[REDACTED\]"#, needs_url: false, src: Src::Fixed(r#"\[REDACTED\]\.(eyJ[\w-]+\.[\w-]+)"#), flags: "", high: false, run: None, redact_only: true, prefilter: Some(r#"\[REDACTED\]\.eyJ"#) },
    Rule { id: "sensitive-assign-escaped", needs: r#"api[_-]?key|secret|token|password|passwd|credential|bearer|authorization|auth[_-]?header|memory[_-]?request[_-]?mac|cookie|session[_-]?(?:id|key)|connection[_-]?string|(?:private|ssh|encryption|signing|access|deploy|master|license)[_-]?key|client[_-]?secret"#, needs_url: false, src: Src::SensitiveAssignEscaped, flags: "i", high: false, run: None, redact_only: true, prefilter: Some(r#"\\["']"#) },
    Rule { id: "aws-access-token", needs: r#"A3T|AKIA|ASIA|ABIA|ACCA"#, needs_url: false, src: Src::Fixed(r#"\b((?:A3T[A-Z0-9]|AKIA|ASIA|ABIA|ACCA)[A-Z2-7]{16})\b"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gcp-api-key", needs: r#"AIza"#, needs_url: false, src: Src::Fixed(r#"\b(AIza[\w-]{35})(?![\w-])"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "google-oauth-client-secret", needs: r#"GOCSPX-"#, needs_url: false, src: Src::Fixed(r#"\bGOCSPX-[\w-]{28}(?![\w-])"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "azure-ad-client-secret", needs: r#"Q~"#, needs_url: false, src: Src::Fixed(r#"(?:^|[\\'"\x60\s>=:(,)])([a-zA-Z0-9_~.]{3}\dQ~[a-zA-Z0-9_~.-]{31,34})(?:$|[\\'"\x60\s<),])"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "digitalocean-pat", needs: r#"dop_v1_"#, needs_url: false, src: Src::Fixed(r#"\b(dop_v1_[a-f0-9]{64})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "digitalocean-access-token", needs: r#"doo_v1_"#, needs_url: false, src: Src::Fixed(r#"\b(doo_v1_[a-f0-9]{64})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "anthropic-api-key", needs: r#"sk-"#, needs_url: false, src: Src::Fixed(r#"\b(sk[-]ant[-]api03-[a-zA-Z0-9_\-]{93}AA)(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "anthropic-admin-api-key", needs: r#"sk-"#, needs_url: false, src: Src::Fixed(r#"\b(sk-ant-admin01-[a-zA-Z0-9_\-]{93}AA)(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "anthropic-oauth-token", needs: r#"sk-"#, needs_url: false, src: Src::Fixed(r#"\b(sk-ant-(?:oat|ort)\d{2}-[\w-]{20,})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: Some(r#"[\w-]"#), redact_only: false, prefilter: None },
    Rule { id: "openai-api-key", needs: r#"sk-"#, needs_url: false, src: Src::Fixed(r#"sk-[A-Za-z0-9_-]{8,200}T3BlbkFJ[A-Za-z0-9_-]{8,200}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "openai-legacy-api-key", needs: r#"sk-"#, needs_url: false, src: Src::Fixed(r#"\bsk-[a-zA-Z0-9]{48}(?![a-zA-Z0-9])"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "huggingface-access-token", needs: r#"hf_"#, needs_url: false, src: Src::Fixed(r#"\b(hf_[a-zA-Z]{34})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "supabase-secret-key", needs: r#"sb_secret_"#, needs_url: false, src: Src::Fixed(r#"\bsb_secret_[A-Za-z0-9_-]{20,}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "supabase-access-token", needs: r#"sbp_"#, needs_url: false, src: Src::Fixed(r#"\bsbp_[a-z0-9]{40,}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "github-pat", needs: r#"ghp_"#, needs_url: false, src: Src::Fixed(r#"ghp_[0-9a-zA-Z]{36}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "github-fine-grained-pat", needs: r#"github_pat_"#, needs_url: false, src: Src::Fixed(r#"github_pat_\w{82}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "github-app-token", needs: r#"ghu_|ghs_"#, needs_url: false, src: Src::Fixed(r#"(?:ghu|ghs)_[0-9a-zA-Z]{36}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "github-oauth", needs: r#"gho_"#, needs_url: false, src: Src::Fixed(r#"gho_[0-9a-zA-Z]{36}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "github-refresh-token", needs: r#"ghr_"#, needs_url: false, src: Src::Fixed(r#"ghr_[0-9a-zA-Z]{36}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-pat", needs: r#"glpat-"#, needs_url: false, src: Src::Fixed(r#"glpat-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-deploy-token", needs: r#"gldt-"#, needs_url: false, src: Src::Fixed(r#"gldt-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-runner-authentication-token", needs: r#"glrt-"#, needs_url: false, src: Src::Fixed(r#"glrt-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-oauth-app-secret", needs: r#"gloas-"#, needs_url: false, src: Src::Fixed(r#"gloas-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-pipeline-trigger-token", needs: r#"glptt-"#, needs_url: false, src: Src::Fixed(r#"glptt-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-kubernetes-agent-token", needs: r#"glagent-"#, needs_url: false, src: Src::Fixed(r#"glagent-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-incoming-mail-token", needs: r#"glimt-"#, needs_url: false, src: Src::Fixed(r#"glimt-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-scim-oauth-token", needs: r#"glsoat-"#, needs_url: false, src: Src::Fixed(r#"glsoat-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-ci-build-token", needs: r#"glcbt-"#, needs_url: false, src: Src::Fixed(r#"glcbt-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-feed-token", needs: r#"glft-"#, needs_url: false, src: Src::Fixed(r#"glft-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "gitlab-feature-flag-client-token", needs: r#"glffct-"#, needs_url: false, src: Src::Fixed(r#"glffct-[\w=-]{20,}(?:\.[0-9a-z]{9})?"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "slack-bot-token", needs: r#"xox"#, needs_url: false, src: Src::Fixed(r#"xoxb-[0-9]{10,13}-[0-9]{10,13}[a-zA-Z0-9-]*"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "slack-user-token", needs: r#"xox"#, needs_url: false, src: Src::Fixed(r#"xox[a-z](?:-[0-9]{10,13}){3}-[a-zA-Z0-9-]{28,34}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "slack-rotation-token", needs: r#"xox"#, needs_url: false, src: Src::Fixed(r#"xoxe(?:\.xox[a-z])?-[0-9]-[A-Za-z0-9-]{28,}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "slack-app-token", needs: r#"xapp-"#, needs_url: false, src: Src::Fixed(r#"xapp-\d-[A-Z0-9]+-\d+-[a-z0-9]+"#), flags: "i", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "slack-workflow-token", needs: r#"xwfp-"#, needs_url: false, src: Src::Fixed(r#"\bxwfp-[a-zA-Z0-9-]{20,}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "slack-webhook-url", needs: r#"hooks\.slack\.com/"#, needs_url: false, src: Src::Fixed(r#"(?:https?://)?hooks\.slack\.com/(?:services|workflows|triggers)/[A-Za-z0-9+/_-]{40,}"#), flags: "i", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "twilio-api-key", needs: r#"SK[0-9a-fA-F]"#, needs_url: false, src: Src::Fixed(r#"SK[0-9a-fA-F]{32}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "sendgrid-api-token", needs: r#"SG\."#, needs_url: false, src: Src::Fixed(r#"\b(SG\.[a-zA-Z0-9=_\-.]{66})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "npm-access-token", needs: r#"npm_"#, needs_url: false, src: Src::Fixed(r#"\b(npm_[a-zA-Z0-9]{36})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "pypi-upload-token", needs: r#"pypi-AgEIcHlwaS5vcmc"#, needs_url: false, src: Src::Fixed(r#"pypi-AgEIcHlwaS5vcmc[\w-]{50,1000}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "databricks-api-token", needs: r#"dapi[a-f0-9]"#, needs_url: false, src: Src::Fixed(r#"\b(dapi[a-f0-9]{32}(?:-\d)?)(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "hashicorp-tf-api-token", needs: r#"\.atlasv1\."#, needs_url: false, src: Src::Fixed(r#"[a-zA-Z0-9]{14}\.atlasv1\.[a-zA-Z0-9\-_=]{60,70}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "pulumi-api-token", needs: r#"pul-"#, needs_url: false, src: Src::Fixed(r#"\b(pul-[a-f0-9]{40})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "postman-api-token", needs: r#"PMAK-"#, needs_url: false, src: Src::Fixed(r#"\b(PMAK-[a-fA-F0-9]{24}-[a-fA-F0-9]{34})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "grafana-api-key", needs: r#"eyJ"#, needs_url: false, src: Src::Fixed(r#"\b(eyJrIjoi[A-Za-z0-9+/]{70,400}={0,3})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "grafana-cloud-api-token", needs: r#"glc_"#, needs_url: false, src: Src::Fixed(r#"\b(glc_[A-Za-z0-9+/]{32,400}={0,3})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "grafana-service-account-token", needs: r#"glsa_"#, needs_url: false, src: Src::Fixed(r#"\b(glsa_[A-Za-z0-9]{32}_[A-Fa-f0-9]{8})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "sentry-user-token", needs: r#"sntryu_"#, needs_url: false, src: Src::Fixed(r#"\b(sntryu_[a-f0-9]{64})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "sentry-org-token", needs: r#"sntrys_"#, needs_url: false, src: Src::Fixed(r#"\bsntrys_eyJpYXQiO[a-zA-Z0-9+/]{10,200}(?:LCJyZWdpb25fdXJs|InJlZ2lvbl91cmwi|cmVnaW9uX3VybCI6)[a-zA-Z0-9+/]{10,200}={0,2}_[a-zA-Z0-9+/]{43}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "stripe-access-token", needs: r#"(?:sk|rk)_(?:test|live|prod)_"#, needs_url: false, src: Src::Fixed(r#"\b((?:sk|rk)_(?:test|live|prod)_[a-zA-Z0-9]{10,99})(?:[\x60'"\s;]|\\[nr]|$)"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "shopify-access-token", needs: r#"shpat_"#, needs_url: false, src: Src::Fixed(r#"shpat_[a-fA-F0-9]{32}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
    Rule { id: "shopify-shared-secret", needs: r#"shpss_"#, needs_url: false, src: Src::Fixed(r#"shpss_[a-fA-F0-9]{32}"#), flags: "", high: true, run: None, redact_only: false, prefilter: None },
];

struct CRule {
    def: &'static Rule,
    prefilter: Option<Re>,
    fixed: Option<Re>,
}

impl CRule {
    fn re(&self, text: &[u16]) -> &Re {
        match self.def.src {
            Src::Fixed(_) => self.fixed.as_ref().unwrap(),
            Src::AuthScheme => &variant(text).auth_scheme_re,
            Src::SensitiveAssign => &variant(text).sensitive_assign_re,
            Src::CloudEnvVar => &variant(text).cloud_env_re,
            Src::SensitiveAssignEscaped => &variant(text).escaped_re,
        }
    }
}

static CRULES: LazyLock<Vec<CRule>> = LazyLock::new(|| {
    RULES
        .iter()
        .map(|def| {
            let flags = def.flags;
            match (&def.src, def.run) {
                (Src::Fixed(src), Some(run)) => {
                    let et = src.strip_suffix(BE).unwrap_or(src);
                    let full = ["(?:(?<!", run, r")|(?<=\\[nr]))(?=", run, "+", BE, ")", run, "*?", src].concat();
                    CRule { def, prefilter: Some(Re::new(et, flags)), fixed: Some(Re::new(&full, flags)) }
                }
                (Src::Fixed(src), None) => CRule { def, prefilter: def.prefilter.map(|p| Re::new(p, "")), fixed: Some(Re::new(src, flags)) },
                _ => CRule { def, prefilter: def.prefilter.map(|p| Re::new(p, "")), fixed: None },
            }
        })
        .collect()
});

fn jt(src: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = src.chars().collect();
    let mut at = 0usize;
    let n = jt_alts(&chars, &mut at)?;
    if at == chars.len() && n.iter().all(|s| s.len() >= 2) { Some(n) } else { None }
}

fn jt_alts(s: &[char], at: &mut usize) -> Option<Vec<String>> {
    let mut t: Vec<String> = Vec::new();
    let mut n: Vec<String> = vec![String::new()];
    loop {
        let c = s.get(*at).copied();
        if c.is_none() || c == Some(')') || c == Some('|') {
            t.extend(n.iter().cloned());
            if c != Some('|') {
                return Some(t);
            }
            *at += 1;
            n = vec![String::new()];
            continue;
        }
        let mut r = jt_atom(s, at)?;
        if s.get(*at) == Some(&'?') {
            *at += 1;
            r.push(String::new());
        }
        n = n.iter().flat_map(|i| r.iter().map(move |o| format!("{i}{o}"))).collect();
    }
}

fn jt_atom(s: &[char], at: &mut usize) -> Option<Vec<String>> {
    const SPECIAL: &str = "\\^$.*+?()[]{}|";
    if s[*at..].starts_with(&['(', '?', ':']) {
        *at += 3;
        let r = jt_alts(s, at)?;
        let ok = s.get(*at) == Some(&')');
        *at += 1;
        return if ok { Some(r) } else { None };
    }
    if s[*at] == '[' {
        let r = s[*at..].iter().position(|&c| c == ']').map(|p| p + *at)?;
        let mut i = Vec::new();
        let mut o = *at + 1;
        while o < r {
            let c = s[o] as u32;
            if s.get(o + 1) == Some(&'-') && o + 2 < r {
                o += 2;
            }
            let hi = s[o] as u32;
            for a in c..=hi {
                i.push(char::from_u32(a)?.to_string());
            }
            if "\\^[".contains(char::from_u32(c)?) || "\\^[".contains(s[o]) || hi > 127 {
                return None;
            }
            o += 1;
        }
        *at = r + 1;
        return if i.is_empty() { None } else { Some(i) };
    }
    let mut n = *at;
    while n < s.len() && !SPECIAL.contains(s[n]) && (s[n] as u32) <= 127 {
        n += 1;
    }
    if s.get(n) == Some(&'?') && n - *at > 1 {
        n -= 1;
    }
    if n > *at {
        let r: String = s[*at..n].iter().collect();
        *at = n;
        return Some(vec![r]);
    }
    let nx = s.get(*at + 1).copied();
    if s[*at] != '\\' || !nx.is_some_and(|c| "\\^$.*+?()[]{}|/-".contains(c)) {
        return None;
    }
    *at += 2;
    nx.map(|c| vec![c.to_string()])
}

struct Ge {
    heads: Vec<u32>,
    rows: Vec<Vec<(Vec<u8>, bool)>>,
    takes_every_text: bool,
}

impl Ge {
    fn new(case_sensitive: &[&str], any_case: &[&str]) -> Ge {
        let mut g = Ge { heads: vec![0; 1024], rows: vec![Vec::new(); 1024], takes_every_text: false };
        for (list, any) in [(case_sensitive, false), (any_case, true)] {
            for r in list {
                let i = jt(r);
                g.takes_every_text |= i.is_none();
                for o in i.unwrap_or_default() {
                    let b = o.as_bytes();
                    let c = (((b[0] & 31) as usize) << 5) | (b[1] & 31) as usize;
                    g.heads[c] |= if b.len() == 2 { u32::MAX } else { 1u32 << (b[2] & 31) };
                    g.rows[c].push((if any { o.to_ascii_lowercase().into_bytes() } else { b.to_vec() }, any));
                }
            }
        }
        g
    }

    fn test(&self, e: &[u16]) -> bool {
        if self.takes_every_text {
            return true;
        }
        let mut s = 0usize;
        for (r, &i) in e.iter().enumerate() {
            if i > 127 || ((self.heads[s] >> (i & 31)) & 1 != 0 && self.stands_at(s, e, r as i64 - 2)) {
                return true;
            }
            s = ((s << 5) | (i & 31) as usize) & 1023;
        }
        self.heads[s] == u32::MAX && self.stands_at(s, e, e.len() as i64 - 2)
    }

    fn stands_at(&self, e: usize, t: &[u16], n: i64) -> bool {
        for (text, any) in &self.rows[e] {
            let mut r = text.len() as i64 - 1;
            while r >= 0 {
                let idx = n + r;
                if idx < 0 || idx as usize >= t.len() {
                    break;
                }
                let mut i = t[idx as usize];
                if *any && (65..=90).contains(&i) {
                    i += 32;
                }
                if i != text[r as usize] as u16 {
                    break;
                }
                r -= 1;
            }
            if r < 0 {
                return true;
            }
        }
        false
    }
}

struct Needs {
    anywhere: Ge,
    in_url: Option<Re>,
}

fn build_needs(items: &[(&'static str, bool, bool)]) -> Needs {
    let (mut cs, mut ac, mut url): (Vec<&str>, Vec<&str>, Vec<&str>) = (vec![], vec![], vec![]);
    for &(needs, needs_url, icase) in items {
        let set = if needs_url { &mut url } else if icase { &mut ac } else { &mut cs };
        if !set.contains(&needs) {
            set.push(needs);
        }
    }
    Needs { anywhere: Ge::new(&cs, &ac), in_url: if url.is_empty() { None } else { Some(Re::new(&url.join("|"), "i")) } }
}

fn may_hold(n: &Needs, t: &[u16]) -> bool {
    t.len() > PN || n.anywhere.test(t) || (includes(t, &u16s("://")) && n.in_url.as_ref().is_some_and(|r| r.test(t)))
}

fn hn_items() -> Vec<(&'static str, bool, bool)> {
    vec![
        (GE_NEEDS, true, false),
        (PK_NEEDS, false, true),
        (Q, false, true),
        (CLOUD_PREFIX, false, true),
    ]
}

static NEEDS_ALL: LazyLock<Needs> = LazyLock::new(|| {
    let mut items: Vec<(&'static str, bool, bool)> = RULES.iter().map(|r| (r.needs, r.needs_url, r.flags.contains('i'))).collect();
    items.extend(hn_items());
    build_needs(&items)
});

static NEEDS_TOKEN: LazyLock<Needs> = LazyLock::new(|| {
    let items: Vec<(&'static str, bool, bool)> = RULES.iter().filter(|r| r.high).map(|r| (r.needs, r.needs_url, r.flags.contains('i'))).collect();
    build_needs(&items)
});

fn ue_split(e: &[u16], t: &[u16]) -> (i64, i64, i64) {
    let n = index_of(e, &u16s("@["), 0);
    let s = n.map_or(0, |n| n + 1);
    let r: i64 = if e.get(s) == Some(&(b'[' as u16)) { s as i64 } else { -1 };
    let i: i64 = if r == -1 { -1 } else { index_of_unit(e, b']' as u16, r as usize + 1).map_or(-1, |p| p as i64) };
    let o = index_of(e, t, if i == -1 { 0 } else { i as usize + 1 }).map_or(-1, |p| p as i64);
    (r, i, o)
}

fn decode_uri_run(run: &[u16]) -> Option<S> {
    let mut bytes = Vec::with_capacity(run.len() / 3);
    for ch in run.chunks(3) {
        let hex = |u: u16| char::from_u32(u as u32).and_then(|c| c.to_digit(16));
        bytes.push((hex(ch[1])? * 16 + hex(ch[2])?) as u8);
    }
    Some(std::str::from_utf8(&bytes).ok()?.encode_utf16().collect())
}

fn u_latin1(run: &[u16]) -> S {
    let mut out = Vec::new();
    let mut i = 0;
    while i < run.len() {
        if run[i] == b'%' as u16 && i + 2 < run.len() {
            let hex = |u: u16| char::from_u32(u as u32).and_then(|c| c.to_digit(16));
            if let (Some(a), Some(b)) = (hex(run[i + 1]), hex(run[i + 2])) {
                let v = a * 16 + b;
                if v == 0 {
                    out.extend_from_slice(&run[i..i + 3]);
                } else {
                    out.push(v as u16);
                }
                i += 3;
                continue;
            }
        }
        out.push(run[i]);
        i += 1;
    }
    out
}

fn ct(e: &[u16]) -> (S, Vec<usize>) {
    if !e.contains(&(b'%' as u16)) {
        return (e.to_vec(), (0..=e.len()).collect());
    }
    let mut t: Vec<usize> = Vec::new();
    let mut n: S = Vec::new();
    let mut s = 0usize;
    for r in match_all(&rx().pct_run, e) {
        for l in s..r[0] {
            t.push(l);
        }
        n.extend_from_slice(&e[s..r[0]]);
        let run = &e[r[0]..r[1]];
        let (i, o): (S, Vec<usize>) = match decode_uri_run(run) {
            Some(i) => {
                let o = char::decode_utf16(i.iter().copied())
                    .map(|c| {
                        let u = c.map(|c| c as u32).unwrap_or(0xFFFD);
                        if u < 128 { 1 } else if u < 2048 { 2 } else if u < 65536 { 3 } else { 4 }
                    })
                    .collect();
                (i, o)
            }
            None => {
                let i = u_latin1(run);
                let o = vec![1; i.len()];
                (i, o)
            }
        };
        let mut c = r[0];
        let mut a = 0usize;
        for l in o {
            let u = if i[a] >= 0xD800 && i[a] < 0xDC00 && a + 1 < i.len() { 2 } else { 1 };
            for _ in 0..u {
                t.push(c);
            }
            a += u;
            c += 3 * l;
        }
        n.extend_from_slice(&i);
        s = r[1];
    }
    for r in s..=e.len() {
        t.push(r);
    }
    n.extend_from_slice(&e[s..]);
    (n, t)
}

fn me_spans(e: &[u16]) -> Vec<(usize, usize)> {
    let (t, from) = ct(e);
    let (_open, close, cut) = ue_split(&t, &u16s("/"));
    let i = if cut == -1 { t.len() } else { cut as usize };
    let mut o = Vec::new();
    let mut c = |a: usize, l: usize| {
        if let Some(u) = last_index_of_unit(&t, b'@' as u16, l as i64 - 1) {
            if u >= a {
                o.push((from[a], from[u]));
            }
        }
    };
    if close == -1 {
        c(0, i);
    } else {
        c(0, close as usize);
        c(close as usize + 1, i);
    }
    o
}

fn de(e: &[u16]) -> Vec<(usize, usize)> {
    let mut t = Vec::new();
    let mut n = Fc::new(e, &rx().ht);
    let mut s = 0usize;
    let mut r = index_of(e, &u16s("://"), 0);
    while let Some(r0) = r {
        let i = r0 + 3;
        if r0 >= s && rx().he.test(slice(e, r0.saturating_sub(8), r0)) {
            s = n.idx(i).min(i + 2048);
            for (o, c) in me_spans(slice(e, i, s)) {
                t.push((i + o, i + c));
            }
        }
        r = index_of(e, &u16s("://"), i);
    }
    t
}

#[derive(Clone, Copy)]
struct Hit {
    key_start: usize,
    value_start: usize,
    rule: usize,
}

struct RuleState<'a> {
    r: &'a UrlRule,
    word: Fc<'a>,
    not_tail: Fc<'a>,
    sep_pos: i64,
    sep_end: i64,
    val_pos: i64,
    val_end: Option<usize>,
    y: i64,
    x: Option<Hit>,
}

struct Scanner<'a> {
    h: &'a [u16],
    rules: Vec<RuleState<'a>>,
}

impl<'a> Scanner<'a> {
    fn new(h: &'a [u16], rules: &'a [UrlRule]) -> Self {
        Scanner {
            h,
            rules: rules
                .iter()
                .map(|r| RuleState {
                    r,
                    word: Fc::new(h, &r.word),
                    not_tail: Fc::new(h, &r.not_tail),
                    sep_pos: -1,
                    sep_end: -1,
                    val_pos: -1,
                    val_end: None,
                    y: -1,
                    x: None,
                })
                .collect(),
        }
    }

    fn rule_next(&mut self, i: usize, m: usize) -> Option<Hit> {
        let h = self.h;
        let rs = &mut self.rules[i];
        if rs.y != -1 && (m as i64) >= rs.y && rs.x.map_or(true, |x| m <= x.key_start) {
            return rs.x;
        }
        rs.y = m as i64;
        rs.x = None;
        let mut d = rs.word.get(m).cloned();
        while let Some(dm) = d {
            let l = dm[1];
            let probe = if rs.r.has_tail { rs.not_tail.idx(l) } else { l };
            if rs.sep_pos != probe as i64 {
                rs.sep_pos = probe as i64;
                rs.sep_end = rs.r.sep.match_at(h, probe).map_or(-1, |e| e as i64);
            }
            if rs.sep_end != -1 {
                rs.x = Some(Hit { key_start: dm[0], value_start: rs.sep_end as usize, rule: i });
                break;
            }
            d = rs.word.get(dm[0] + 1).cloned();
        }
        rs.x
    }

    fn next(&mut self, s: usize) -> Vec<Hit> {
        let mut r: Vec<Hit> = Vec::new();
        for i in 0..self.rules.len() {
            if let Some(o) = self.rule_next(i, s) {
                if r.is_empty() || o.key_start <= r[0].key_start {
                    if !r.is_empty() && o.key_start == r[0].key_start {
                        r.push(o);
                    } else {
                        r = vec![o];
                    }
                }
            }
        }
        r
    }

    fn value_end(&mut self, hit: &Hit) -> Option<usize> {
        let h = self.h;
        let rs = &mut self.rules[hit.rule];
        let m = hit.value_start as i64;
        if rs.val_pos != m {
            rs.val_pos = m;
            rs.val_end = rs.r.value.match_at(h, hit.value_start);
        }
        rs.val_end
    }
}

#[derive(Clone, Copy)]
struct Ui {
    start: usize,
    end: usize,
    separator_end: usize,
    login_end: usize,
}

struct HostPart {
    start: usize,
    field_end: usize,
    last_encoded_at: i64,
}

#[derive(Clone, Copy)]
struct Item {
    start: usize,
    end: usize,
    userinfo: Option<Ui>,
}

fn fe_scan(e: &[u16]) -> (Vec<Ui>, Vec<HostPart>) {
    let mut t: Vec<Ui> = Vec::new();
    let mut n: Vec<HostPart> = Vec::new();
    let sep = u16s("://");
    if !includes(e, &sep) {
        return (t, n);
    }
    let rx = rx();
    let mut s = Fc::new(e, &rx.ot);
    let mut r = Fc::new(e, &rx.slash);
    let mut i = Fc::new(e, &rx.dt);
    let mut o = Fc::new(e, &rx.vt);
    let mut c = Fc::new(e, &rx.slash);
    let mut a = Fc::new(e, &rx.zt);
    let mut l = Fc::new(e, &rx.qmark);
    let mut u = Fc::new(e, &rx.nt);
    let mut g = Fc::new(e, &rx.at);
    let mut h = Fc::new(e, &rx.p40);
    let mut aa = Fc::new(e, &rx.ze);
    let mut f = Fc::new(e, &rx.colon_pct);
    let mut p = Fc::new(e, &rx.delims);
    let mut y = Occ::new(e, false);
    let mut x = Occ::new(e, true);
    let len = e.len();
    let mut m = index_of(e, &sep, 0);
    while let Some(m0) = m {
        let d = m0 + 3;
        let big_l = index_of(e, &sep, d);
        let big_s = s.idx(d);
        let big_h = g.idx(d);
        let pre = slice(e, m0.saturating_sub(8), m0);
        let big_i: i64;
        if rx.d_el.test(pre) {
            let rr = l.idx(d).min(big_s);
            let v = u.idx(d).min(rr);
            big_i = if big_h < rr { y.at(d, rr).max(x.at(big_h, rr)) } else { y.at(d, r.idx(d).min(big_s)).max(x.at(d, v)) };
            if big_i <= d as i64 {
                let nn = rr.min(a.idx(d));
                n.push(HostPart { start: d, field_end: v.min(nn), last_encoded_at: x.at(d, nn) });
            }
        } else {
            let mut rr = r.idx(d).min(big_s);
            let v = big_s.min(big_l.unwrap_or(len));
            let nn = rx.he.test(pre);
            let z = if nn { i.get(d).cloned() } else { None };
            let le = if nn { rx.kt.exec_from(slice(e, d, d + 3), 0) } else { None };
            let pairs: [(i64, usize); 2] = [
                (le.as_ref().map_or(-1, |m| (d + m[1] - m[0]) as i64), v),
                (z.as_ref().filter(|z| z[0] < v).map_or(-1, |z| z[1] as i64), big_s),
            ];
            for (de_, it) in pairs {
                let ke = if de_ == -1 { big_s } else { o.idx(de_ as usize) };
                if ke < it {
                    rr = rr.max(c.idx(ke).min(big_s));
                }
            }
            big_i = y.at(d, rr).max(x.at(d, rr));
        }
        if big_i > d as i64 {
            let ii = big_i as usize;
            let separator_end = ii + if e.get(ii) == Some(&(b'@' as u16)) { 1 } else { 3 };
            let login_end = if big_h <= ii { big_h } else { h.idx(d).min(ii) };
            t.push(Ui { start: d, end: ii, separator_end, login_end });
        } else {
            let rr = aa.idx(d);
            if rr > d && rr < big_s.min(r.idx(d)).min(p.idx(d)) && f.idx(d) < rr {
                t.push(Ui { start: d, end: rr, separator_end: rr, login_end: rr });
            }
        }
        m = big_l;
    }
    (t, n)
}

struct ZeState<'a> {
    next_key: Scanner<'a>,
    plain_keys: Scanner<'a>,
    next_line_end: Fc<'a>,
    span: i64,
    line_end: i64,
    resume_at: usize,
    overflow_quotes: Fc<'a>,
    overflow_s: i64,
    overflow_r: usize,
    len: usize,
}

impl ZeState<'_> {
    fn overflow_end(&mut self, i: usize) -> usize {
        if self.line_end != self.overflow_s {
            self.overflow_s = self.line_end;
            self.overflow_r = if (self.overflow_quotes.idx(i) as i64) < self.overflow_s { self.len } else { self.overflow_s as usize };
        }
        self.overflow_r
    }
}

fn gt_check(e: &[u16], t: &Ui, n: &mut ZeState) -> bool {
    if e.get(t.end) != Some(&(b'@' as u16))
        || rx().mt.test(slice(e, t.start, t.end))
        || !rx().ut.test(slice_i(e, (t.start as i64 - 36).max(0), t.start as i64 - 3))
    {
        return false;
    }
    let mut s = n.plain_keys.next(t.start);
    while !s.is_empty() && s[0].key_start < t.end {
        if s.iter().any(|r| r.value_start == t.end) {
            return false;
        }
        let k = s[0].key_start + 1;
        s = n.plain_keys.next(k);
    }
    true
}

fn ze(e: &[u16], t: Item, n: &mut ZeState) -> Item {
    if let Some(ui) = &t.userinfo {
        if gt_check(e, ui, n) {
            return t;
        }
    }
    let mut s = t.end;
    n.resume_at = n.resume_at.max(t.start);
    let mut r = n.next_key.next(n.resume_at);
    while !r.is_empty() && r[0].key_start < s {
        let i = r[0].key_start;
        if i as i64 > n.line_end {
            let l = n.next_line_end.idx(i);
            n.span = 64 * (l as i64 - n.line_end);
            n.line_end = l as i64;
        }
        let mut o: Option<usize> = None;
        let mut c = r[0];
        for l in r.clone() {
            o = n.next_key.value_end(&l);
            if o.is_some() {
                c = l;
                break;
            }
        }
        let a = o.unwrap_or(c.value_start);
        n.span -= a as i64 - i as i64;
        if n.span < 0 {
            return Item { start: t.start, end: s.max(n.overflow_end(t.start)), userinfo: None };
        }
        s = s.max(a);
        n.resume_at = c.value_start;
        r = n.next_key.next(n.resume_at);
    }
    if s == t.end { t } else { Item { start: t.start, end: s, userinfo: None } }
}

fn vt(e: &[u16], t: (usize, usize)) -> (usize, usize) {
    let Some(&n) = (if t.1 >= 1 { e.get(t.1 - 1) } else { None }) else {
        return t;
    };
    if !rx().pt.test(&[n]) {
        return t;
    }
    let count = slice(e, t.0, t.1).iter().filter(|&&c| c == n).count();
    if count % 2 == 1 { (t.0, t.1 - 1) } else { t }
}

fn yt(mut e: Vec<Item>) -> Vec<Item> {
    e.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    let mut t: Vec<Item> = Vec::new();
    for n in e {
        match t.last_mut() {
            Some(s) if n.start < s.end => *s = Item { start: s.start, end: s.end.max(n.end), userinfo: None },
            _ => t.push(n),
        }
    }
    t
}

fn ve(e: &[u16], rules: &[UrlRule]) -> Vec<(usize, usize)> {
    let (n, s) = fe_scan(e);
    if n.is_empty() && s.is_empty() {
        return Vec::new();
    }
    let rx = rx();
    let mut i = Fc::new(e, &rx.stops);
    let mut o = Fc::new(e, &rx.ot);
    let mut c: Vec<(usize, usize, usize)> = Vec::new();
    let mut a: Vec<Item> = Vec::new();
    for f in &n {
        c.push((f.start, f.end, f.login_end));
        a.push(Item { start: f.start, end: f.end, userinfo: Some(*f) });
    }
    let mut l = Scanner::new(e, rules);
    for f in &s {
        let Some(p) = l.next(f.start).first().copied() else { continue };
        if p.key_start < f.field_end && includes(slice(e, f.start, p.key_start), &u16s("%")) {
            let y = if f.last_encoded_at > p.key_start as i64 { f.last_encoded_at as usize } else { p.value_start };
            c.push((f.start, y, y));
            a.push(if y > p.value_start {
                Item { start: f.start, end: y, userinfo: Some(Ui { start: f.start, end: y, separator_end: y + 3, login_end: y }) }
            } else {
                Item { start: f.start, end: y, userinfo: None }
            });
        }
    }
    if a.is_empty() {
        return Vec::new();
    }
    c.sort_by_key(|x| x.0);
    let mut u = Scanner::new(e, rules);
    let mut g = 0usize;
    let mut f = 0usize;
    let mut p = u.next(f);
    while !p.is_empty() {
        let mut y: Option<Hit> = None;
        let mut x: Option<usize> = None;
        for d in p.clone() {
            x = u.value_end(&d);
            if x.is_some() {
                y = Some(d);
                break;
            }
        }
        let (Some(y), Some(x)) = (y, x) else {
            f = p[0].key_start + 1;
            p = u.next(f);
            continue;
        };
        while g < c.len() && c[g].0 <= y.key_start {
            g += 1;
        }
        if let Some(m) = c.get(g) {
            if m.0 < x {
                let d = e.get(y.value_start).copied();
                let quoted = matches!(d, Some(q) if q == b'"' as u16 || q == b'\'' as u16) && x > y.value_start + 1 && Some(&d.unwrap()) == e.get(x - 1);
                let sx = if quoted { x.max(m.1) } else { o.idx(x.max(m.1).max(i.idx(m.2 + 1))) };
                a.push(Item { start: y.value_start, end: sx, userinfo: None });
            }
        }
        f = x;
        p = u.next(f);
    }
    let mut h = ZeState {
        next_key: Scanner::new(e, rules),
        plain_keys: Scanner::new(e, rules),
        next_line_end: Fc::new(e, &rx.lt),
        span: 0,
        line_end: -1,
        resume_at: 0,
        overflow_quotes: Fc::new(e, &rx.quote_g),
        overflow_s: -1,
        overflow_r: e.len(),
        len: e.len(),
    };
    let mut out: Vec<Item> = Vec::new();
    for f in yt(a) {
        match out.last().copied() {
            Some(p) if f.start < p.end => {
                let last = out.pop().unwrap();
                out.push(ze(e, Item { start: last.start, end: p.end.max(f.end), userinfo: None }, &mut h));
            }
            _ => out.push(ze(e, f, &mut h)),
        }
    }
    out.into_iter().map(|f| if f.userinfo.is_some() { (f.start, f.end) } else { vt(e, (f.start, f.end)) }).collect()
}

static LN: LazyLock<Re> = LazyLock::new(|| Re::new(r#"\][^\s"'>}|,;&`)\]]*"#, "y"));

fn quoted_span(s: &[u16]) -> bool {
    s.len() >= 2 && (s[0] == b'"' as u16 || s[0] == b'\'' as u16) && s[s.len() - 1] == s[0]
}

fn capo(c: &[usize], i: usize) -> Option<(usize, usize)> {
    if 2 * i + 1 < c.len() { cap(c, i) } else { None }
}

fn st(e: &[u16], ka: &KeyAssign) -> Vec<(usize, usize)> {
    let mut i: Vec<(usize, usize)> = Vec::new();
    let mut o: Option<usize> = None;
    let mut c = 0usize;
    let mut last = 0usize;
    while let Some(l) = exec_g(&ka.assign, e, &mut last) {
        let (ua, ub) = capo(&l, 1).or_else(|| capo(&l, 2)).or_else(|| capo(&l, 3)).expect("assign group");
        let ulen = ub - ua;
        let g = l[1];
        let h = g - ulen;
        let mut a = if ulen <= 512 { ka.next_key.match_at(e, h) } else { None };
        if let Some(av) = a {
            if av < g && ka.value_ws.match_at(e, av).is_none() {
                a = None;
            }
        }
        if ka.skips_strays && o.is_some_and(|oo| l[0] >= oo) && l[0] < c && a.is_none() {
            o = None;
            last = c;
            continue;
        }
        if o.is_some_and(|oo| l[0] < oo) {
            let f = quoted_span(&e[ua..ub]);
            let p = if f && c <= h { 1 } else { 0 };
            let end = if f { None } else { LN.match_at(e, g) };
            i.push((h + p, end.unwrap_or(g - p)));
        }
        c = g;
        o = a;
        if o.is_some() {
            last = h;
        }
    }
    i
}

fn dn(e: &[u16]) -> Vec<(usize, usize)> {
    let v = variant(e);
    let mut s = st(e, &v.empty);
    if rx().ft.test(e) {
        s.extend(st(e, &v.escaped));
    }
    s
}

fn se(e: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    let mut t: Vec<(usize, usize)> = e.into_iter().filter(|&(s, r)| r > s).collect();
    t.sort_by_key(|x| x.0);
    let mut n: Vec<(usize, usize)> = Vec::new();
    for (s, r) in t {
        match n.last_mut() {
            Some(i) if s <= i.1 => i.1 = i.1.max(r),
            _ => n.push((s, r)),
        }
    }
    n
}

fn he(re: &Re, h: &[u16], last: &mut usize) -> Option<Caps> {
    let mut n = exec_g(re, h, last);
    while let Some(c) = &n {
        match capo(c, 1) {
            Some((a, b)) if rx().dash_test.test(&h[a..b]) => {
                *last = c[0] + 1;
                n = exec_g(re, h, last);
            }
            _ => break,
        }
    }
    n
}

fn xe(e: &[u16], t: usize, n: bool) -> Option<(usize, usize)> {
    let rx = rx();
    let (sre, rre) = if n { (&rx.pk_begin_loose, &rx.pk_end_loose) } else { (&rx.pk_begin, &rx.pk_end) };
    let mut sl = t;
    let i = he(sre, e, &mut sl)?;
    let mut rl = i[1] + SN;
    let mut o = he(rre, e, &mut rl)?;
    while e.get(o[0]) == Some(&(b'[' as u16)) {
        match he(rre, e, &mut rl) {
            Some(c) => o = c,
            None => break,
        }
    }
    Some((i[0], o[1]))
}

fn mt(e: &[u16], t: usize, n: bool) -> Vec<(usize, usize)> {
    let mut s = Vec::new();
    let mut r = xe(e, t, n);
    while let Some(x) = r {
        s.push(x);
        r = xe(e, x.1, n);
    }
    s
}

fn pt(e: &[u16]) -> Vec<(usize, usize)> {
    let y = u16s("-----");
    let j = u16s("BEGIN");
    let t = y.len();
    let mut n = index_of(e, &y, 0);
    let at = |i: usize| e.get(i).copied().unwrap_or(0) as u32;
    while let Some(mut nn) = n {
        while at(nn + t) == 45 {
            nn += 1;
        }
        let mut s = 0usize;
        while s < j.len() && (at(nn + t + s) | 32) == (j[s] as u32 | 32) {
            s += 1;
        }
        if s == j.len() {
            return mt(e, nn, false);
        }
        n = index_of(e, &y, nn + t);
    }
    Vec::new()
}

fn c_po(e: &[u16]) -> S {
    let t = pt(e);
    if t.is_empty() {
        return e.to_vec();
    }
    let mut n = Vec::new();
    let mut s = 0usize;
    for (a, b) in t {
        n.extend_from_slice(&e[s..a]);
        n.extend(u16s(REDACTED));
        s = b;
    }
    n.extend_from_slice(&e[s..]);
    n
}

fn on(e: &[u16]) -> Vec<(usize, usize)> {
    let mut t = Vec::new();
    if !rx().redacted_i.test(e) {
        return t;
    }
    for (n, s) in mt(e, 0, true) {
        let mut r = n;
        for i in match_all(&rx().pk_inner, &e[n..s]) {
            t.push((r, n + i[0]));
            r = n + i[1];
        }
        t.push((r, s));
    }
    t.into_iter().filter(|&(a, b)| b - a >= 10).collect()
}

fn tt(e: &[u16]) -> Tracked {
    let ranges: Vec<(usize, usize, S)> = pt(e).into_iter().map(|(a, b)| (a, b, u16s(REDACTED))).collect();
    f_replace(g_track(e), &ranges)
}

fn ne(e: &[u16]) -> Vec<(usize, usize)> {
    let v = variant(e);
    let n = dn(e);
    let s: Vec<(usize, usize)> = ve(e, &v.url_rules)
        .into_iter()
        .map(|(o, c)| {
            let a = if quoted_span(slice(e, o, c)) { 1 } else { 0 };
            (o + a, c - a)
        })
        .collect();
    let r = de(e);
    let i = on(e);
    if r.is_empty() && n.is_empty() && i.is_empty() {
        return s;
    }
    let mut all = s;
    all.extend(r);
    all.extend(n);
    all.extend(i);
    se(all)
}

fn me_rule(r: &CRule, include_redact_only: bool, text: &[u16]) -> bool {
    (include_redact_only || !r.def.redact_only) && r.prefilter.as_ref().map_or(true, |p| p.test(text))
}

fn redact_context(e: &[u16], include_redact_only: bool) -> S {
    let mut n = c_po(e);
    for r in CRULES.iter() {
        if !r.def.high && me_rule(r, include_redact_only, &n) {
            n = replace_all(r.re(&n), &n, x_repl);
        }
    }
    n
}

fn redact_tokens(e: &[u16]) -> S {
    let mut t = e.to_vec();
    for r in CRULES.iter() {
        if r.def.high && r.prefilter.as_ref().map_or(true, |p| p.test(&t)) {
            t = replace_all(r.re(&t), &t, x_repl);
        }
    }
    t
}

const LABEL_WORDS: [(&str, &str); 19] = [
    ("aws", "AWS"), ("gcp", "GCP"), ("api", "API"), ("pat", "PAT"), ("ad", "AD"), ("tf", "TF"), ("oauth", "OAuth"), ("npm", "NPM"),
    ("pypi", "PyPI"), ("jwt", "JWT"), ("ci", "CI"), ("scim", "SCIM"), ("github", "GitHub"), ("gitlab", "GitLab"), ("openai", "OpenAI"),
    ("digitalocean", "DigitalOcean"), ("huggingface", "HuggingFace"), ("hashicorp", "HashiCorp"), ("sendgrid", "SendGrid"),
];

pub(crate) fn scan(text: &str) -> Vec<(&'static str, String)> {
    let e = u16s(text);
    let mut found = Vec::new();
    for r in CRULES.iter() {
        if r.def.high && r.prefilter.as_ref().map_or(true, |p| p.test(&e)) && r.re(&e).test(&e) {
            let label: Vec<String> = r.def.id.split('-').map(|word| match LABEL_WORDS.iter().find(|(key, _)| *key == word) {
                Some((_, spelled)) => spelled.to_string(),
                None => {
                    let mut chars = word.chars();
                    chars.next().map_or(String::new(), |first| first.to_uppercase().chain(chars).collect())
                }
            }).collect();
            found.push((r.def.id, label.join(" ")));
        }
    }
    if xe(&e, 0, true).is_some() {
        found.push(("private-key", "Private Key".to_string()));
    }
    found
}

const DISPLAY_TAIL: &str = r"(?=[^a-zA-Z0-9_\-+=]|$)";
const DISPLAY_LEAD: &str = r"(?<![a-zA-Z0-9_\-])";
const DISPLAY_RUN: &str = r"[\w=-]";
const DISPLAY_RUN_RULES: [&str; 11] = [
    "gitlab-pat", "gitlab-deploy-token", "gitlab-runner-authentication-token", "gitlab-oauth-app-secret",
    "gitlab-pipeline-trigger-token", "gitlab-kubernetes-agent-token", "gitlab-incoming-mail-token",
    "gitlab-scim-oauth-token", "gitlab-ci-build-token", "gitlab-feed-token", "gitlab-feature-flag-client-token",
];

static DISPLAY_RULES: LazyLock<Vec<(Option<Re>, Re)>> = LazyLock::new(|| {
    RULES
        .iter()
        .filter(|def| def.high)
        .filter_map(|def| {
            let Src::Fixed(src) = def.src else { return None };
            let core = src.strip_suffix(BE).unwrap_or(src);
            Some(if DISPLAY_RUN_RULES.contains(&def.id) {
                let full = ["(?<!", DISPLAY_RUN, ")(?=", DISPLAY_RUN, "+", DISPLAY_TAIL, ")", DISPLAY_RUN, "*?", DISPLAY_LEAD, "(", core, ")", DISPLAY_TAIL].concat();
                (Some(Re::new(core, def.flags)), Re::new(&full, def.flags))
            } else {
                (None, Re::new(&[DISPLAY_LEAD, core, DISPLAY_TAIL].concat(), def.flags))
            })
        })
        .collect()
});

fn display_repl(whole: &[u16], g1: Option<&[u16]>) -> S {
    let secret = g1.unwrap_or(whole);
    let kept = secret.iter().any(|unit| char::from_u32(u32::from(*unit)).is_some_and(|ch| "$`|;&<>()/.@:~*?\\".contains(ch) || ch.is_whitespace()));
    if kept { whole.to_vec() } else { x_repl(whole, g1) }
}

pub(crate) fn redact_for_display(text: &str) -> String {
    let mut out = u16s(text);
    for (prefilter, re) in DISPLAY_RULES.iter() {
        if prefilter.as_ref().is_some_and(|prefilter| !prefilter.test(&out)) {
            continue;
        }
        out = replace_all(re, &out, display_repl);
    }
    from_u16(&out)
}

pub(crate) fn redact_value_for_display(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_for_display(text)),
        Value::Array(items) => Value::Array(items.iter().map(redact_value_for_display).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, item)| {
                    let item = match item {
                        Value::String(text) => {
                            let lead = format!("{key}: ");
                            let masked = redact_for_display(&format!("{lead}{text}"));
                            Value::String(match masked.strip_prefix(&lead) {
                                Some(rest) => rest.to_string(),
                                None => redact_for_display(text),
                            })
                        }
                        other => redact_value_for_display(other),
                    };
                    (key.clone(), item)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn tracked_rules(e: Tracked, high: bool, include_redact_only: bool) -> Tracked {
    let mut s = e;
    for r in CRULES.iter() {
        if r.def.high == high && me_rule(r, include_redact_only, &s.text) {
            let re = r.re(&s.text);
            s = le(s, re);
        }
    }
    s
}

fn tracked_context(e: &[u16], include_redact_only: bool) -> Tracked {
    tracked_rules(tt(e), false, include_redact_only)
}

fn tracked_by_rules(e: &[u16], include_redact_only: bool) -> Tracked {
    tracked_rules(tracked_context(e, include_redact_only), true, false)
}

fn redact_only_rules(e: &[u16]) -> S {
    let mut t = e.to_vec();
    for r in CRULES.iter() {
        if r.def.redact_only && me_rule(r, true, &t) {
            t = replace_all(r.re(&t), &t, x_repl);
        }
    }
    t
}

fn jbi(e: &[u16]) -> S {
    redact_tokens(&redact_context(e, false))
}

fn redact_with_url_ranges(e: &[u16]) -> S {
    let t = ne(e);
    if !t.is_empty() {
        return o_apply(tracked_by_rules(e, true), &t).text;
    }
    let n = redact_context(e, true);
    if may_hold(&NEEDS_TOKEN, &n) { redact_tokens(&n) } else { n }
}

fn redact(e: &[u16]) -> S {
    if !may_hold(&NEEDS_ALL, e) {
        return e.to_vec();
    }
    redact_with_url_ranges(e)
}

fn si(e: &[u16]) -> S {
    match std::panic::catch_unwind(|| redact(e)) {
        Ok(v) => v,
        Err(_) => u16s(HIDDEN),
    }
}

const CUT_MARGIN: usize = 16384;

fn head_units(t: &[u16], n: usize) -> S {
    if t.len() <= n {
        return t.to_vec();
    }
    let head = &t[..n];
    match head.last() {
        Some(unit) if (0xD800..=0xDBFF).contains(unit) => head[..n - 1].to_vec(),
        _ => head.to_vec(),
    }
}

fn redact_tokens_head(e: &[u16], t: usize) -> S {
    let mut n = t + 2 * CUT_MARGIN;
    loop {
        if e.len() <= n {
            return redact_tokens(e);
        }
        let s = redact_tokens(&e[..n]);
        if let Some(r) = s.len().checked_sub(CUT_MARGIN).filter(|r| *r >= t) {
            return head_units(&s, r);
        }
        n *= 2;
    }
}

fn redacted_head(e: &[u16], t: usize) -> S {
    let n = ne(e);
    if n.is_empty() {
        return redact_tokens_head(&redact_context(e, true), t);
    }
    let s = tracked_context(e, true);
    let mut r = t + 2 * CUT_MARGIN;
    loop {
        if s.text.len() <= r {
            return o_apply(tracked_rules(s, true, false), &n).text;
        }
        let i = tracked_rules(ue(&s, 0, r), true, false);
        if let Some(o) = i.text.len().checked_sub(CUT_MARGIN).filter(|o| *o >= t) {
            let c = head_units(&i.text, o).len();
            let a = o_apply(ue(&i, 0, c), &n);
            if a.text.len() >= t {
                return a.text;
            }
        }
        r *= 2;
    }
}

pub fn redact_head(text: &str, units: usize) -> String {
    let e = u16s(text);
    match std::panic::catch_unwind(|| redacted_head(&e, units)) {
        Ok(v) => from_u16(&v),
        Err(_) => HIDDEN.to_string(),
    }
}

fn starts_with(h: &[u16], p: &[u16]) -> bool {
    h.len() >= p.len() && h[..p.len()] == *p
}

fn f_el(key: &[u16], value: &[u16]) -> S {
    match std::panic::catch_unwind(|| n_value(key, value)) {
        Ok(v) => v,
        Err(_) => u16s(HIDDEN),
    }
}

fn n_value(e: &[u16], t: &[u16]) -> S {
    let n = concat(&[e, &u16s(": ")]);
    let s = concat(&[&n, t]);
    let r = ne(&s);
    if r.is_empty() {
        let a = redact(&s);
        if starts_with(&a, &n) {
            return a[n.len()..].to_vec();
        }
        let l = jbi(&s);
        return if starts_with(&l, &n) { redact_only_rules(&l[n.len()..]) } else { redact(t) };
    }
    let mut i: Vec<(usize, usize)> = Vec::new();
    for &(a, l) in &r {
        if l > n.len() {
            i.push((a.max(n.len()), l));
        }
    }
    let o = tracked_by_rules(&s, true);
    if starts_with(&o.text, &n) {
        return o_apply(o, &i).text[n.len()..].to_vec();
    }
    let c = tracked_by_rules(&s, false);
    if starts_with(&c.text, &n) {
        redact_only_rules(&o_apply(c, &i).text[n.len()..])
    } else {
        redact(t)
    }
}

fn sensitive_key(g: &[u16]) -> bool {
    variant(g).key_word.test(g)
}

fn array_index(k: &str) -> Option<u32> {
    if k.is_empty() || !k.bytes().all(|b| b.is_ascii_digit()) || (k.len() > 1 && k.starts_with('0')) {
        return None;
    }
    k.parse::<u64>().ok().filter(|&n| n < u32::MAX as u64).map(|n| n as u32)
}

fn js_entries(m: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut idx: Vec<(u32, &String, &Value)> = Vec::new();
    let mut rest: Vec<(&String, &Value)> = Vec::new();
    for (k, v) in m {
        match array_index(k) {
            Some(n) => idx.push((n, k, v)),
            None => rest.push((k, v)),
        }
    }
    idx.sort_by_key(|x| x.0);
    idx.into_iter().map(|(_, k, v)| (k, v)).chain(rest).collect()
}

fn finish_object(m: Map<String, Value>) -> Value {
    if m.keys().any(|k| array_index(k).is_some()) {
        let mut out = Map::new();
        for (k, v) in js_entries(&m) {
            out.insert(k.clone(), v.clone());
        }
        Value::Object(out)
    } else {
        Value::Object(m)
    }
}

fn p_el(e: &[S]) -> Vec<S> {
    let n: Vec<S> = e.iter().map(|k| si(k)).collect();
    if n.iter().zip(e).all(|(a, b)| a == b) {
        return n;
    }
    let mut s: std::collections::HashSet<S> = n.iter().zip(e).filter(|(a, b)| a == b).map(|(a, _)| a.clone()).collect();
    let mut r: std::collections::HashMap<S, usize> = std::collections::HashMap::new();
    n.iter()
        .zip(e)
        .map(|(i, orig)| {
            if i == orig {
                return i.clone();
            }
            let mut c = i.clone();
            let mut a = r.get(i).copied().unwrap_or(2);
            while s.contains(&c) {
                c = concat(&[i, &u16s(&format!(" ({a})"))]);
                a += 1;
            }
            r.insert(i.clone(), a);
            s.insert(c.clone());
            c
        })
        .collect()
}

fn redact_str_u(s: &str) -> String {
    from_u16(&si(&u16s(s)))
}

pub fn redact_value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(redact_str_u(s)),
        Value::Array(a) => Value::Array(a.iter().map(redact_value).collect()),
        Value::Object(m) => {
            let entries = js_entries(m);
            let keys: Vec<S> = entries.iter().map(|(k, _)| u16s(k)).collect();
            let r = p_el(&keys);
            let mut n = Map::new();
            for (idx, (_, c)) in entries.iter().enumerate() {
                let a = from_u16(&r[idx]);
                let val = match c {
                    Value::String(s) => Value::String(from_u16(&f_el(&keys[idx], &u16s(s)))),
                    other => redact_value(other),
                };
                n.insert(a, val);
            }
            finish_object(n)
        }
        other => other.clone(),
    }
}

fn ns_hex(redacted: &[u16], original: &[u16]) -> S {
    if includes(original, &u16s("api-request")) {
        replace_all(&rx().hex64, redacted, |_, _| u16s(REDACTED))
    } else {
        redacted.to_vec()
    }
}

pub fn redact_api_request_hex(original: &str, redacted: &str) -> String {
    from_u16(&ns_hex(&u16s(redacted), &u16s(original)))
}

pub fn redact_str(s: &str) -> String {
    redact_str_u(s)
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Data,
    CredentialProperty,
    CredentialPropertyNames,
    PropertyNames,
}

fn en(v: &Value) -> Value {
    match v {
        Value::String(_) | Value::Object(_) | Value::Array(_) => Value::String(REDACTED.to_string()),
        other => other.clone(),
    }
}

fn in_set(g: &str) -> bool {
    matches!(g, "type" | "description" | "title")
}

fn js(e: &Value, s: Mode) -> Value {
    match e {
        Value::String(t) => {
            let orig = u16s(t);
            Value::String(from_u16(&ns_hex(&si(&orig), &orig)))
        }
        Value::Array(a) => Value::Array(a.iter().map(|g| js(g, Mode::Data)).collect()),
        Value::Object(m) => {
            let o = m.get("type").is_some_and(|t| t.as_str() == Some("object"));
            let mut y = Map::new();
            for (g, t) in js_entries(m) {
                let c = t.is_object();
                let mut p = false;
                let mut d = Mode::Data;
                let gu = u16s(g);
                match s {
                    Mode::CredentialProperty => {
                        if c && (g == "items" || (g == "properties" && o)) {
                            d = if g == "items" { Mode::CredentialProperty } else { Mode::CredentialPropertyNames };
                        } else if in_set(g) && t.is_array() {
                            let arr = t
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|x| match x {
                                    Value::String(s) => Value::String(redact_str_u(s)),
                                    other => en(other),
                                })
                                .collect();
                            y.insert(redact_str_u(g), Value::Array(arr));
                            continue;
                        } else {
                            p = !in_set(g) || c;
                        }
                    }
                    Mode::CredentialPropertyNames => {
                        p = !c;
                        d = Mode::CredentialProperty;
                    }
                    Mode::PropertyNames if c => {
                        d = if sensitive_key(&gu) { Mode::CredentialProperty } else { Mode::Data };
                    }
                    _ => {
                        if g == "properties" && c && o {
                            d = Mode::PropertyNames;
                        } else {
                            p = sensitive_key(&gu);
                        }
                    }
                }
                let key = redact_str_u(g);
                let val = if p {
                    en(t)
                } else if let Value::String(ts) = t {
                    let tu = u16s(ts);
                    Value::String(from_u16(&ns_hex(&f_el(&gu, &tu), &tu)))
                } else {
                    js(t, d)
                };
                y.insert(key, val);
            }
            finish_object(y)
        }
        other => other.clone(),
    }
}

pub fn redact_transcript_value(v: &Value) -> Value {
    js(v, Mode::Data)
}

fn js_number(x: f64) -> String {
    if x == 0.0 {
        return "0".to_string();
    }
    if !x.is_finite() {
        return "null".to_string();
    }
    let neg = x < 0.0;
    let sci = format!("{:e}", x.abs());
    let (mant, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let sign = if e < 0 { '-' } else { '+' };
        if k == 1 { format!("{digits}e{sign}{}", e.abs()) } else { format!("{}.{}e{sign}{}", &digits[..1], &digits[1..], e.abs()) }
    };
    if neg { format!("-{body}") } else { body }
}

fn stringify_into(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&js_number(number_f64(n))),
        Value::String(s) => stringify_str(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                stringify_into(x, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, x)) in js_entries(m).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                stringify_str(k, out);
                out.push(':');
                stringify_into(x, out);
            }
            out.push('}');
        }
    }
}

fn number_f64(n: &Number) -> f64 {
    n.as_f64().unwrap_or(f64::NAN)
}

fn stringify_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn json_stringify(v: &Value) -> String {
    let mut s = String::new();
    stringify_into(v, &mut s);
    s
}

pub fn redact_jsonl(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            if line.is_empty() {
                return String::new();
            }
            let body = line.strip_prefix('\u{feff}').unwrap_or(line);
            match serde_json::from_str::<Value>(body) {
                Ok(v) if !v.is_null() => json_stringify(&js(&v, Mode::Data)),
                _ => redact_api_request_hex(line, &redact_str_u(line)),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub const CREDENTIAL_SCAN_WINDOW: usize = 65536;

const SCAN_OVERLAP: usize = 8192;

fn nt(e: &str, n: &str, min: u32, s: &str, a: &str, u: &str) -> String {
    format!(r"(?:\b{e}{u}{n}{{{min},}}{a}|{e}{s}{n}{{{min},}}{a})")
}

fn be(e: &str) -> String {
    format!(r"(?={e}{{0,64}}[0-9])")
}

fn qn(n: u32) -> String {
    format!(r"(?=[A-Za-z0-9_-]{{0,64}}?(?=[A-Za-z0-9]{{{n}}})(?=[A-Za-z0-9]{{0,64}}[0-9])(?=[A-Za-z0-9]{{0,64}}[A-Za-z]))")
}

static DETECTORS: LazyLock<Vec<Re>> = LazyLock::new(|| {
    vec![
        Re::new(r"\bBearer\s{1,512}(?=[A-Za-z0-9._~+/=-](?:[A-Za-z0-9._~+/=-]|%(?!20)[0-9A-Fa-f]{2}){15})(?:eyJ|(?=(?:[A-Za-z0-9._~+/=-]|%(?!20)[0-9A-Fa-f]{2}){0,64}[0-9=]))", "i"),
        Re::new(r":\s{0,512}Basic\s{1,512}(?=[A-Za-z0-9+/=]{16})(?=[A-Za-z0-9+/=]{0,64}[0-9=])", "i"),
        Re::new(r"\bsk-(?=[A-Za-z0-9_-]{20})(?=[A-Za-z0-9_-]{0,64}[0-9])", ""),
        Re::new(&nt("sk-ant-", "[A-Za-z0-9_-]", 8, &qn(8), "", ""), ""),
        Re::new(&nt("sk-(?:proj|svcacct|admin)-", "[A-Za-z0-9_-]", 20, &qn(20), "", ""), ""),
        Re::new(r"(^|[^A-Za-z0-9+])(?:AKIA|ASIA|ABIA|ACCA|A3T[A-Z0-9])[A-Z0-9]{16}(?![A-Za-z0-9+=])", ""),
        Re::new(&nt("gh[opusr]_", "[A-Za-z0-9]", 20, &be("[A-Za-z0-9]"), "", ""), ""),
        Re::new(r"github_pat_[A-Za-z0-9_]{82,}", ""),
        Re::new(r"sq0(?:atp|csp)-[A-Za-z0-9_-]{22,}", ""),
        Re::new(r"(^|[^A-Za-z0-9+/])EAAA[A-Za-z0-9+/=%_-]{56,}", ""),
        Re::new(&nt("gl(?:pat|dt|rt|ft|soat|oas|agent|ptt|cbt|imt|ffct)-", "[A-Za-z0-9_=-]", 20, &be("[A-Za-z0-9_=-]"), r"(?:\.[0-9a-z]{9})?", ""), ""),
        Re::new(&nt(r"(?:xox[abe-z](?:\.xox[a-z])?|xapp|xwfp)-", "[A-Za-z0-9+/=%_-]", 10, "(?=[0-9])", "", &be("[A-Za-z0-9+/=%_-]")), "i"),
        Re::new(&format!(r"(?:\bxox[cd]-[A-Za-z0-9+/=%_-]{{10,}}|xox[cd]-{}[A-Za-z0-9+/=%_-]{{16,}})", be("[A-Za-z0-9+/=%_-]")), "i"),
        Re::new(r"hooks\.slack\.com/(?:services|workflows|triggers)/[A-Za-z0-9/_-]+", "i"),
        Re::new(r"(^|[^A-Za-z0-9+_-])AIza[A-Za-z0-9_-]{35}(?![A-Za-z0-9+=_-])", ""),
        Re::new(r"(^|[^A-Za-z0-9+_-])GOCSPX-[A-Za-z0-9_-]{28}(?![A-Za-z0-9+=_-])", ""),
        Re::new(r"(^|[^A-Za-z0-9+_-])[sr]k_(?:live|test|prod)_(?=[A-Za-z0-9]{0,64}[0-9])[A-Za-z0-9]{24,}(?![A-Za-z0-9+=_-])", ""),
        Re::new(r"\beyJ(?:[A-Za-z0-9_-]{256}|[A-Za-z0-9_-]{8,2048}\.[A-Za-z0-9_-]{10})", ""),
    ]
});

fn yst(h: &[u16]) -> bool {
    DETECTORS.iter().any(|re| re.test(h))
}

pub fn flags_secret(text: &str) -> bool {
    let h = u16s(text);
    if h.len() <= CREDENTIAL_SCAN_WINDOW {
        return yst(&h);
    }
    let step = CREDENTIAL_SCAN_WINDOW - SCAN_OVERLAP;
    let mut start = 0;
    while start < h.len() {
        if yst(&h[start..(start + CREDENTIAL_SCAN_WINDOW).min(h.len())]) {
            return true;
        }
        start += step;
    }
    false
}

pub fn paste_marker_ids(text: &str) -> Vec<u64> {
    static MARKER: LazyLock<Re> = LazyLock::new(|| {
        Re::new(r"\[(?:Pasted text|Image|\.\.\.Truncated text|✦ Team setup guide) #(\d+)(?: \+\d+ lines)?(?:\.)*\]", "g")
    });
    if !text.contains(" #") {
        return Vec::new();
    }
    let h = u16s(text);
    match_all(&MARKER, &h)
        .iter()
        .filter_map(|c| cap(c, 1))
        .map(|(a, b)| from_u16(&h[a..b]).parse().unwrap_or(0))
        .filter(|id| *id > 0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn display_redaction_masks_whole_tokens_and_keeps_shell_or_path_text() {
        let pat = format!("ghp_{}", "a1B2".repeat(9));
        assert_eq!(redact_for_display(&format!("curl -H {pat} x")), "curl -H [REDACTED] x");
        assert_eq!(redact_for_display(&format!("x{pat}")), format!("x{pat}"));
        let gitlab = format!("glpat-{}", "Ab3-".repeat(6));
        assert_eq!(redact_for_display(&format!("token={gitlab}")), "token=[REDACTED]");
        let dotted = format!("glpat-{}.abcdefghi", "Ab3x".repeat(6));
        assert_eq!(redact_for_display(&dotted), dotted);
        let value = json!({"command": format!("run {pat}"), "args": [pat.clone()], "n": 1});
        assert_eq!(redact_value_for_display(&value), json!({"command": "run [REDACTED]", "args": ["[REDACTED]"], "n": 1}));
    }

    fn z_json(t: &ZText) -> Value {
        json!({
            "sensitiveKeyWord": t.sensitive_key_word,
            "authScheme": t.auth_scheme,
            "sensitiveAssign": t.sensitive_assign,
            "cloudEnvVar": t.cloud_env_var,
            "sensitiveAssignEscaped": t.sensitive_assign_escaped,
            "nextKey": t.next_key,
            "nextKeyOrEscaped": t.next_key_or_escaped,
            "urlKeyRules": t.url_key_rules.iter().map(|[w, t, s, v]| json!({"word": w, "tail": t, "separator": s, "value": v})).collect::<Vec<_>>(),
        })
    }

    fn patterns_json() -> Value {
        let (run, members) = run_and_members(true);
        let te: Vec<Value> = RULES
            .iter()
            .map(|r| {
                json!({
                    "id": r.id,
                    "needs": r.needs,
                    "needsUrl": r.needs_url,
                    "source": match r.src { Src::Fixed(s) => s, _ => "fn" },
                    "flags": r.flags,
                    "conf": if r.high { "high" } else { "low" },
                    "run": r.run,
                    "redactOnly": r.redact_only,
                    "prefilter": r.prefilter,
                })
            })
            .collect();
        json!({
            "Q": Q,
            "Ee": EE_AUTH,
            "ye": YE_CLOUD,
            "yXe": YXE,
            "YBi": YBI,
            "fPo": run,
            "en": EN_SOURCE.as_str(),
            "ut": z_json(&z_text(&run, &members)),
            "qt": z_json(&z_text("", "")),
            "te": te,
        })
    }

    fn run_case(c: &Value) -> String {
        let inp = &c["in"];
        let r = match c["fn"].as_str().unwrap() {
            "Si" => Value::String(redact_str(inp.as_str().unwrap())),
            "U3" => redact_value(inp),
            "VMr" => redact_transcript_value(inp),
            "Ns" => Value::String(redact_api_request_hex(inp["original"].as_str().unwrap(), inp["redacted"].as_str().unwrap())),
            "xn" => Value::String(redact_jsonl(inp.as_str().unwrap())),
            "patterns" => patterns_json(),
            other => panic!("unknown fn {other}"),
        };
        json_stringify(&r)
    }

    fn run_lines(src: &str) -> Vec<String> {
        src.lines().filter(|l| !l.is_empty()).map(|l| run_case(&serde_json::from_str(l).unwrap())).collect()
    }

    #[test]
    fn redact_probe() {
        let (Ok(i), Ok(o)) = (crate::runtime_env::var("REDACT_PROBE_IN"), crate::runtime_env::var("REDACT_PROBE_OUT")) else {
            return;
        };
        let out = run_lines(&std::fs::read_to_string(i).unwrap());
        std::fs::write(o, out.join("\n") + "\n").unwrap();
    }


    fn re(src: &str, flags: &str) -> jsre::Re {
        jsre::Re::new(src, flags)
    }

    fn find(r: &jsre::Re, s: &str) -> Option<(usize, usize)> {
        r.exec_from(&u16s(s), 0).map(|c| (c[0], c[1]))
    }

    #[test]
    fn jsre_follows_javascript_semantics() {
        let r = re(r"(?<![0-9a-f])[0-9a-f]{4}(?![0-9a-f])", "");
        assert_eq!(find(&r, "xx abcde abcd"), Some((9, 13)));
        let r = re(r#"(["'])a.*?\1"#, "");
        assert_eq!(find(&r, r#"x 'ab' "cd" 'a"b'"#), Some((2, 6)));
        let r = re("k", "i");
        assert_eq!(find(&r, "\u{212a}K"), Some((1, 2)));
        assert_eq!(find(&re("s", "i"), "\u{17f}S"), Some((1, 2)));
        assert_eq!(find(&re(r"\s", ""), "\u{85}\u{feff}"), Some((1, 2)));
        assert_eq!(find(&re(r"a[^]b", ""), "a\nb"), Some((0, 3)));
        assert_eq!(find(&re("x", ""), "\u{1F600}x"), Some((2, 3)));
        assert_eq!(find(&re(r"^..x", ""), "\u{1F600}x"), Some((0, 3)));
        assert_eq!(find(&re(r"[\uDC00-\uDFFF]", ""), "a\u{1F600}"), Some((2, 3)));
        let r = re("ab+", "y");
        assert_eq!(r.match_at(&u16s("xabb"), 1), Some(4));
        assert_eq!(r.match_at(&u16s("xabb"), 0), None);
        assert_eq!(find(&re(r"(?:a|b)*?c", ""), "abac"), Some((0, 4)));
        assert_eq!(find(&re(r"(?:a*)*b", ""), "aaab"), Some((0, 4)));
        assert_eq!(find(&re(r"a{,2}", ""), "a{,2}"), Some((0, 5)));
    }

    #[test]
    fn ecmascript_number_and_key_order() {
        assert_eq!(js_number(1e21), "1e+21");
        assert_eq!(js_number(1.5e-7), "1.5e-7");
        assert_eq!(js_number(123456789012345680000.0), "123456789012345680000");
        assert_eq!(js_number(0.000001), "0.000001");
        assert_eq!(js_number(-0.0), "0");
        let v: Value = serde_json::from_str(r#"{"b":1,"2":2,"a":3,"1":4}"#).unwrap();
        assert_eq!(json_stringify(&v), r#"{"1":4,"2":2,"b":1,"a":3}"#);
    }

    #[test]
    fn redaction_basics() {
        let tok = format!("ghp_{}", "a".repeat(36));
        assert_eq!(redact_str(&format!("see {tok} now")), "see [REDACTED] now");
        assert_eq!(redact_str("plain text"), "plain text");
        assert_eq!(redact_str("https://user:pass@example.com/x"), "https://[REDACTED]@example.com/x");
        let hex = "ab".repeat(32);
        assert_eq!(redact_api_request_hex("api-request", &format!("x {hex}")), "x [REDACTED]");
        assert_eq!(redact_api_request_hex("other", &format!("x {hex}")), format!("x {hex}"));
        let out = redact_jsonl(&format!("{{\"token\":\"abc\"}}\nnot json {tok}\n"));
        assert_eq!(out, "{\"token\":\"[REDACTED]\"}\nnot json [REDACTED]\n");
        let schema = json!({"type":"object","properties":{"password":{"type":"string","description":"the password"}}});
        assert_eq!(redact_transcript_value(&schema), schema);
    }

    #[test]
    fn detector_flags_credentials_not_ordinary_text() {
        let key = format!("sk-ant-api03-{}AA", "Az09".repeat(22) + "Az1");
        assert!(flags_secret(&format!("use {key}")));
        assert!(flags_secret(&format!("!echo {}", format!("ghp_{}", "a1B2".repeat(9)))));
        assert!(flags_secret(&format!("Authorization: Basic {}", "qqc9".repeat(8))));
        assert!(flags_secret(&format!("see {}", format!("xoxb-1234567890-1234567890-{}", "a1".repeat(14)))));
        assert!(flags_secret(&format!("hook {}", "https://hooks.slack.com/services/aA1bB2cC3dD4eE5fF6gG7hH8iI9jJ0kK1lL2mM3nN4")));
        assert!(!flags_secret("fix the login redirect bug"));
        assert!(!flags_secret(""));
    }

    #[test]
    fn oauth_tokens_of_either_issuer_version_are_found_and_hidden_whole() {
        for version in ["oat01", "oat02", "ort02"] {
            let token = format!("sk-ant-{version}-{}", "Ab9_-".repeat(10));
            assert!(scan(&format!("export CLAUDE_CODE_OAUTH_TOKEN={token}\n")).iter().any(|(id, _)| *id == "anthropic-oauth-token"), "{version}");
            let shown = redact_str(&format!("CLAUDE_CODE_OAUTH_TOKEN={token} rest"));
            assert!(!shown.contains(&token[12..]), "{version}: {shown}");
            assert!(shown.ends_with(" rest"), "{version}: {shown}");
        }
    }

    #[test]
    fn detector_scans_long_text_in_overlapping_windows() {
        let key = format!("sk-ant-api03-{}AA", "Az09".repeat(22) + "Az1");
        assert!(!flags_secret(&"x ".repeat(40_000)));
        assert!(flags_secret(&format!("{}{key}", "x ".repeat(40_000))));
        assert!(flags_secret(&format!("{} {key}", "x".repeat(CREDENTIAL_SCAN_WINDOW - 7))));
    }

    #[test]
    fn paste_marker_ids_match_the_display_grammar() {
        assert_eq!(paste_marker_ids("run [Pasted text #1] then [Image #2 +3 lines]"), vec![1, 2]);
        assert_eq!(paste_marker_ids("[Pasted text #12.]"), vec![12]);
        assert_eq!(paste_marker_ids("[Pasted text #1] [Pasted text #12]"), vec![1, 12]);
        assert!(paste_marker_ids("no markers here").is_empty());
        assert!(paste_marker_ids("[Pasted text #0]").is_empty());
    }
}
