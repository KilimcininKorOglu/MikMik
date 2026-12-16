use super::ident::{is_identifier_char, is_identifier_start};
use super::parser::per_level;

/// Nesting charges of the parser's budget, measured like its own (2.1.346
/// reads at most this deep in a `return`; one level more is refused).
const CAPTURE: u64 = per_level(16829);
/// `(?:` and lookaround groups.
const GROUP: u64 = per_level(23302);
/// Each class of a `v`-mode class, the outermost included.
const CLASS_SET: u64 = per_level(17820);

pub(super) enum Invalid {
    Syntax(String),
    /// The pattern nests deeper than the parser's budget leaves it.
    TooDeep,
}

/// Validates a regular expression read where `room` of the nesting budget
/// is left.
pub(super) fn validate(pattern: &[u16], flags: &[u16], room: u64) -> Result<(), Invalid> {
    validate_flags(flags).map_err(Invalid::Syntax)?;
    let unicode_sets = flags.contains(&(b'v' as u16));
    let unicode = flags.contains(&(b'u' as u16));
    let mut state = State {
        src: pattern,
        switch_u: unicode || unicode_sets,
        switch_v: unicode_sets,
        switch_n: unicode || unicode_sets,
        pos: 0,
        last_int: 0.0,
        last_string: Vec::new(),
        last_assertion_is_quantifiable: false,
        num_capturing_parens: 0.0,
        max_back_reference: 0.0,
        group_names: Vec::new(),
        back_reference_names: Vec::new(),
        branches: Vec::new(),
        branch_id: None,
        room,
        depth: 0,
    };
    state.pattern()?;
    // Reparse with +N when the ~N parse saw a GroupName.
    if !state.switch_n && !state.group_names.is_empty() {
        state.switch_n = true;
        state.pattern()?;
    }
    Ok(())
}

fn validate_flags(flags: &[u16]) -> Result<(), String> {
    const VALID: &[u8] = b"gimuysdv";
    let mut u = false;
    let mut v = false;
    for (i, &flag) in flags.iter().enumerate() {
        if flag > 0x7F || !VALID.contains(&(flag as u8)) {
            return Err("Invalid regular expression flag".to_string());
        }
        if flags[i + 1..].contains(&flag) {
            return Err("Duplicate regular expression flag".to_string());
        }
        if flag == b'u' as u16 {
            u = true;
        }
        if flag == b'v' as u16 {
            v = true;
        }
    }
    if u && v {
        return Err("Invalid regular expression flag".to_string());
    }
    Ok(())
}

type R<T> = Result<T, Invalid>;

const CHARSET_NONE: u8 = 0;
const CHARSET_OK: u8 = 1;
const CHARSET_STRING: u8 = 2;

struct Branch {
    parent: Option<usize>,
    base: usize,
}

struct State<'a> {
    src: &'a [u16],
    switch_u: bool,
    switch_v: bool,
    switch_n: bool,
    pos: usize,
    last_int: f64,
    last_string: Vec<u32>,
    last_assertion_is_quantifiable: bool,
    num_capturing_parens: f64,
    max_back_reference: f64,
    group_names: Vec<(Vec<u32>, Vec<usize>)>,
    back_reference_names: Vec<Vec<u32>>,
    branches: Vec<Branch>,
    branch_id: Option<usize>,
    room: u64,
    depth: u64,
}

fn is_syntax_character(ch: i64) -> bool {
    ch == 0x24
        || (0x28..=0x2B).contains(&ch)
        || ch == 0x2E
        || ch == 0x3F
        || (0x5B..=0x5E).contains(&ch)
        || (0x7B..=0x7D).contains(&ch)
}

fn is_regexp_identifier_start(ch: i64) -> bool {
    ch >= 0 && (is_identifier_start(ch as u32, true) || ch == 0x24 || ch == 0x5F)
}

fn is_regexp_identifier_part(ch: i64) -> bool {
    ch >= 0
        && (is_identifier_char(ch as u32, true)
            || ch == 0x24
            || ch == 0x5F
            || ch == 0x200C
            || ch == 0x200D)
}

fn is_control_letter(ch: i64) -> bool {
    (0x41..=0x5A).contains(&ch) || (0x61..=0x7A).contains(&ch)
}

fn is_decimal_digit(ch: i64) -> bool {
    (0x30..=0x39).contains(&ch)
}

fn is_octal_digit(ch: i64) -> bool {
    (0x30..=0x37).contains(&ch)
}

fn is_hex_digit(ch: i64) -> bool {
    is_decimal_digit(ch) || (0x41..=0x46).contains(&ch) || (0x61..=0x66).contains(&ch)
}

fn hex_to_int(ch: i64) -> f64 {
    (if (0x41..=0x46).contains(&ch) {
        10 + ch - 0x41
    } else if (0x61..=0x66).contains(&ch) {
        10 + ch - 0x61
    } else {
        ch - 0x30
    }) as f64
}

fn is_character_class_escape(ch: i64) -> bool {
    matches!(ch, 0x64 | 0x44 | 0x73 | 0x53 | 0x77 | 0x57)
}

fn is_unicode_property_name_character(ch: i64) -> bool {
    is_control_letter(ch) || ch == 0x5F
}

fn is_unicode_property_value_character(ch: i64) -> bool {
    is_unicode_property_name_character(ch) || is_decimal_digit(ch)
}

fn is_regular_expression_modifier(ch: i64) -> bool {
    ch == 0x69 || ch == 0x6D || ch == 0x73
}

fn is_class_set_reserved_double_punctuator_character(ch: i64) -> bool {
    ch == 0x21
        || (0x23..=0x26).contains(&ch)
        || (0x2A..=0x2C).contains(&ch)
        || ch == 0x2E
        || (0x3A..=0x40).contains(&ch)
        || ch == 0x5E
        || ch == 0x60
        || ch == 0x7E
}

fn is_class_set_syntax_character(ch: i64) -> bool {
    ch == 0x28
        || ch == 0x29
        || ch == 0x2D
        || ch == 0x2F
        || (0x5B..=0x5D).contains(&ch)
        || (0x7B..=0x7D).contains(&ch)
}

fn is_class_set_reserved_punctuator(ch: i64) -> bool {
    ch == 0x21
        || ch == 0x23
        || ch == 0x25
        || ch == 0x26
        || ch == 0x2C
        || ch == 0x2D
        || (0x3A..=0x3E).contains(&ch)
        || ch == 0x40
        || ch == 0x60
        || ch == 0x7E
}

fn ascii_eq(cps: &[u32], word: &str) -> bool {
    cps.len() == word.len() && cps.iter().zip(word.bytes()).all(|(&c, b)| c == b as u32)
}

fn in_table(table: &[&str], cps: &[u32]) -> bool {
    table.iter().any(|w| ascii_eq(cps, w))
}

impl State<'_> {
    fn raise<T>(&self, message: &str) -> R<T> {
        Err(Invalid::Syntax(format!(
            "Invalid regular expression: /{}/: {}",
            String::from_utf16_lossy(self.src),
            message
        )))
    }

    /// Reads one nesting level that charges `cost`.
    fn nest<T>(&mut self, cost: u64, read: impl FnOnce(&mut Self) -> R<T>) -> R<T> {
        self.depth += cost;
        if self.depth > self.room {
            return Err(Invalid::TooDeep);
        }
        let result = read(self);
        self.depth -= cost;
        result
    }

    fn at(&self, i: usize, force_u: bool) -> i64 {
        let s = self.src;
        let l = s.len();
        if i >= l {
            return -1;
        }
        let c = s[i] as i64;
        if !(force_u || self.switch_u) || c <= 0xD7FF || c >= 0xE000 || i + 1 >= l {
            return c;
        }
        let next = s[i + 1] as i64;
        if (0xDC00..=0xDFFF).contains(&next) {
            (c << 10) + next - 0x35F_DC00
        } else {
            c
        }
    }

    fn next_index(&self, i: usize, force_u: bool) -> usize {
        let s = self.src;
        let l = s.len();
        if i >= l {
            return l;
        }
        let c = s[i];
        if !(force_u || self.switch_u)
            || c <= 0xD7FF
            || c >= 0xE000
            || i + 1 >= l
            || !(0xDC00..=0xDFFF).contains(&s[i + 1])
        {
            return i + 1;
        }
        i + 2
    }

    fn current(&self) -> i64 {
        self.at(self.pos, false)
    }

    fn current_f(&self, force_u: bool) -> i64 {
        self.at(self.pos, force_u)
    }

    fn lookahead(&self) -> i64 {
        self.at(self.next_index(self.pos, false), false)
    }

    fn advance(&mut self) {
        self.pos = self.next_index(self.pos, false);
    }

    fn advance_f(&mut self, force_u: bool) {
        self.pos = self.next_index(self.pos, force_u);
    }

    fn eat(&mut self, ch: i64) -> bool {
        if self.current() == ch {
            self.advance();
            true
        } else {
            false
        }
    }

    fn eat_chars(&mut self, chs: &[i64]) -> bool {
        let mut pos = self.pos;
        for &ch in chs {
            let current = self.at(pos, false);
            if current == -1 || current != ch {
                return false;
            }
            pos = self.next_index(pos, false);
        }
        self.pos = pos;
        true
    }

    fn new_branch(&mut self, parent: Option<usize>, base: Option<usize>) -> usize {
        let id = self.branches.len();
        self.branches.push(Branch {
            parent,
            base: base.unwrap_or(id),
        });
        id
    }

    fn separated_from(&self, this: usize, alt: Option<usize>) -> bool {
        let mut s = Some(this);
        while let Some(si) = s {
            let mut o = alt;
            while let Some(oi) = o {
                if self.branches[si].base == self.branches[oi].base && si != oi {
                    return true;
                }
                o = self.branches[oi].parent;
            }
            s = self.branches[si].parent;
        }
        false
    }

    fn pattern(&mut self) -> R<()> {
        self.pos = 0;
        self.last_int = 0.0;
        self.last_string.clear();
        self.last_assertion_is_quantifiable = false;
        self.num_capturing_parens = 0.0;
        self.max_back_reference = 0.0;
        self.group_names.clear();
        self.back_reference_names.clear();
        self.branches.clear();
        self.branch_id = None;

        self.disjunction()?;

        if self.pos != self.src.len() {
            if self.eat(0x29) {
                return self.raise("Unmatched ')'");
            }
            if self.eat(0x5D) || self.eat(0x7D) {
                return self.raise("Lone quantifier brackets");
            }
        }
        if self.max_back_reference > self.num_capturing_parens {
            return self.raise("Invalid escape");
        }
        for name in &self.back_reference_names {
            if !self.group_names.iter().any(|(n, _)| n == name) {
                return self.raise("Invalid named capture referenced");
            }
        }
        Ok(())
    }

    fn disjunction(&mut self) -> R<()> {
        let parent = self.branch_id;
        self.branch_id = Some(self.new_branch(parent, None));
        self.alternative()?;
        while self.eat(0x7C) {
            let cur = self.branch_id.expect("branch set in disjunction");
            let (p, b) = (self.branches[cur].parent, self.branches[cur].base);
            self.branch_id = Some(self.new_branch(p, Some(b)));
            self.alternative()?;
        }
        let cur = self.branch_id.expect("branch set in disjunction");
        self.branch_id = self.branches[cur].parent;

        if self.eat_quantifier(true)? {
            return self.raise("Nothing to repeat");
        }
        if self.eat(0x7B) {
            return self.raise("Lone quantifier brackets");
        }
        Ok(())
    }

    fn alternative(&mut self) -> R<()> {
        while self.pos < self.src.len() && self.eat_term()? {}
        Ok(())
    }

    fn eat_term(&mut self) -> R<bool> {
        if self.eat_assertion()? {
            if self.last_assertion_is_quantifiable && self.eat_quantifier(false)? && self.switch_u {
                return self.raise("Invalid quantifier");
            }
            return Ok(true);
        }
        let atom = if self.switch_u {
            self.eat_atom()?
        } else {
            self.eat_extended_atom()?
        };
        if atom {
            self.eat_quantifier(false)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn eat_assertion(&mut self) -> R<bool> {
        let start = self.pos;
        self.last_assertion_is_quantifiable = false;

        if self.eat(0x5E) || self.eat(0x24) {
            return Ok(true);
        }

        if self.eat(0x5C) {
            if self.eat(0x42) || self.eat(0x62) {
                return Ok(true);
            }
            self.pos = start;
        }

        if self.eat(0x28) && self.eat(0x3F) {
            let lookbehind = self.eat(0x3C);
            if self.eat(0x3D) || self.eat(0x21) {
                self.nest(GROUP, Self::disjunction)?;
                if !self.eat(0x29) {
                    return self.raise("Unterminated group");
                }
                self.last_assertion_is_quantifiable = !lookbehind;
                return Ok(true);
            }
        }

        self.pos = start;
        Ok(false)
    }

    fn eat_quantifier(&mut self, no_error: bool) -> R<bool> {
        if self.eat_quantifier_prefix(no_error)? {
            self.eat(0x3F);
            return Ok(true);
        }
        Ok(false)
    }

    fn eat_quantifier_prefix(&mut self, no_error: bool) -> R<bool> {
        Ok(self.eat(0x2A) || self.eat(0x2B) || self.eat(0x3F) || self.eat_braced_quantifier(no_error)?)
    }

    fn eat_braced_quantifier(&mut self, no_error: bool) -> R<bool> {
        let start = self.pos;
        if self.eat(0x7B) {
            let mut max = -1.0;
            if self.eat_decimal_digits() {
                let min = self.last_int;
                if self.eat(0x2C) && self.eat_decimal_digits() {
                    max = self.last_int;
                }
                if self.eat(0x7D) {
                    if max != -1.0 && max < min && !no_error {
                        return self.raise("numbers out of order in {} quantifier");
                    }
                    return Ok(true);
                }
            }
            if self.switch_u && !no_error {
                return self.raise("Incomplete quantifier");
            }
            self.pos = start;
        }
        Ok(false)
    }

    fn eat_atom(&mut self) -> R<bool> {
        Ok(self.eat_pattern_characters()
            || self.eat(0x2E)
            || self.eat_reverse_solidus_atom_escape()?
            || self.eat_character_class()?
            || self.eat_uncapturing_group()?
            || self.eat_capturing_group()?)
    }

    fn eat_reverse_solidus_atom_escape(&mut self) -> R<bool> {
        let start = self.pos;
        if self.eat(0x5C) {
            if self.eat_atom_escape()? {
                return Ok(true);
            }
            self.pos = start;
        }
        Ok(false)
    }

    fn eat_uncapturing_group(&mut self) -> R<bool> {
        let start = self.pos;
        if self.eat(0x28) {
            if self.eat(0x3F) {
                let add = self.eat_modifiers();
                let has_hyphen = self.eat(0x2D);
                if !add.is_empty() || has_hyphen {
                    for (i, m) in add.iter().enumerate() {
                        if add[i + 1..].contains(m) {
                            return self.raise("Duplicate regular expression modifiers");
                        }
                    }
                    if has_hyphen {
                        let remove = self.eat_modifiers();
                        if add.is_empty() && remove.is_empty() && self.current() == 0x3A {
                            return self.raise("Invalid regular expression modifiers");
                        }
                        for (i, m) in remove.iter().enumerate() {
                            if remove[i + 1..].contains(m) || add.contains(m) {
                                return self.raise("Duplicate regular expression modifiers");
                            }
                        }
                    }
                }
                if self.eat(0x3A) {
                    self.nest(GROUP, Self::disjunction)?;
                    if self.eat(0x29) {
                        return Ok(true);
                    }
                    return self.raise("Unterminated group");
                }
            }
            self.pos = start;
        }
        Ok(false)
    }

    fn eat_capturing_group(&mut self) -> R<bool> {
        if self.eat(0x28) {
            self.group_specifier()?;
            self.nest(CAPTURE, Self::disjunction)?;
            if self.eat(0x29) {
                self.num_capturing_parens += 1.0;
                return Ok(true);
            }
            return self.raise("Unterminated group");
        }
        Ok(false)
    }

    fn eat_modifiers(&mut self) -> Vec<i64> {
        let mut modifiers = Vec::new();
        loop {
            let ch = self.current();
            if ch == -1 || !is_regular_expression_modifier(ch) {
                break;
            }
            modifiers.push(ch);
            self.advance();
        }
        modifiers
    }

    fn eat_extended_atom(&mut self) -> R<bool> {
        Ok(self.eat(0x2E)
            || self.eat_reverse_solidus_atom_escape()?
            || self.eat_character_class()?
            || self.eat_uncapturing_group()?
            || self.eat_capturing_group()?
            || self.eat_invalid_braced_quantifier()?
            || self.eat_extended_pattern_character())
    }

    fn eat_invalid_braced_quantifier(&mut self) -> R<bool> {
        if self.eat_braced_quantifier(true)? {
            return self.raise("Nothing to repeat");
        }
        Ok(false)
    }

    fn eat_syntax_character(&mut self) -> bool {
        let ch = self.current();
        if is_syntax_character(ch) {
            self.last_int = ch as f64;
            self.advance();
            return true;
        }
        false
    }

    fn eat_pattern_characters(&mut self) -> bool {
        let start = self.pos;
        loop {
            let ch = self.current();
            if ch == -1 || is_syntax_character(ch) {
                break;
            }
            self.advance();
        }
        self.pos != start
    }

    fn eat_extended_pattern_character(&mut self) -> bool {
        let ch = self.current();
        if ch != -1
            && ch != 0x24
            && !(0x28..=0x2B).contains(&ch)
            && ch != 0x2E
            && ch != 0x3F
            && ch != 0x5B
            && ch != 0x5E
            && ch != 0x7C
        {
            self.advance();
            return true;
        }
        false
    }

    fn group_specifier(&mut self) -> R<()> {
        if self.eat(0x3F) {
            if !self.eat_group_name()? {
                return self.raise("Invalid group");
            }
            let branch = self.branch_id;
            let idx = self.group_names.iter().position(|(n, _)| *n == self.last_string);
            match idx {
                Some(i) => {
                    for &alt in &self.group_names[i].1 {
                        if !self.separated_from(alt, branch) {
                            return self.raise("Duplicate capture group name");
                        }
                    }
                    self.group_names[i].1.push(branch.expect("inside disjunction"));
                }
                None => {
                    let name = self.last_string.clone();
                    self.group_names.push((name, vec![branch.expect("inside disjunction")]));
                }
            }
        }
        Ok(())
    }

    fn eat_group_name(&mut self) -> R<bool> {
        self.last_string.clear();
        if self.eat(0x3C) {
            if self.eat_regexp_identifier_name()? && self.eat(0x3E) {
                return Ok(true);
            }
            return self.raise("Invalid capture group name");
        }
        Ok(false)
    }

    fn eat_regexp_identifier_name(&mut self) -> R<bool> {
        self.last_string.clear();
        if self.eat_regexp_identifier_start()? {
            self.last_string.push(self.last_int as u32);
            while self.eat_regexp_identifier_part()? {
                self.last_string.push(self.last_int as u32);
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn eat_regexp_identifier_start(&mut self) -> R<bool> {
        let start = self.pos;
        let mut ch = self.current_f(true);
        self.advance_f(true);
        if ch == 0x5C && self.eat_regexp_unicode_escape_sequence(true)? {
            ch = self.last_int as i64;
        }
        if is_regexp_identifier_start(ch) {
            self.last_int = ch as f64;
            return Ok(true);
        }
        self.pos = start;
        Ok(false)
    }

    fn eat_regexp_identifier_part(&mut self) -> R<bool> {
        let start = self.pos;
        let mut ch = self.current_f(true);
        self.advance_f(true);
        if ch == 0x5C && self.eat_regexp_unicode_escape_sequence(true)? {
            ch = self.last_int as i64;
        }
        if is_regexp_identifier_part(ch) {
            self.last_int = ch as f64;
            return Ok(true);
        }
        self.pos = start;
        Ok(false)
    }

    fn eat_atom_escape(&mut self) -> R<bool> {
        if self.eat_back_reference()
            || self.eat_character_class_escape()? != CHARSET_NONE
            || self.eat_character_escape()?
            || (self.switch_n && self.eat_k_group_name()?)
        {
            return Ok(true);
        }
        if self.switch_u {
            if self.current() == 0x63 {
                return self.raise("Invalid unicode escape");
            }
            return self.raise("Invalid escape");
        }
        Ok(false)
    }

    fn eat_back_reference(&mut self) -> bool {
        let start = self.pos;
        if self.eat_decimal_escape() {
            let n = self.last_int;
            if self.switch_u {
                if n > self.max_back_reference {
                    self.max_back_reference = n;
                }
                return true;
            }
            if n <= self.num_capturing_parens {
                return true;
            }
            self.pos = start;
        }
        false
    }

    fn eat_k_group_name(&mut self) -> R<bool> {
        if self.eat(0x6B) {
            if self.eat_group_name()? {
                let name = self.last_string.clone();
                self.back_reference_names.push(name);
                return Ok(true);
            }
            return self.raise("Invalid named reference");
        }
        Ok(false)
    }

    fn eat_character_escape(&mut self) -> R<bool> {
        Ok(self.eat_control_escape()
            || self.eat_c_control_letter()
            || self.eat_zero()
            || self.eat_hex_escape_sequence()?
            || self.eat_regexp_unicode_escape_sequence(false)?
            || (!self.switch_u && self.eat_legacy_octal_escape_sequence())
            || self.eat_identity_escape())
    }

    fn eat_c_control_letter(&mut self) -> bool {
        let start = self.pos;
        if self.eat(0x63) {
            if self.eat_control_letter() {
                return true;
            }
            self.pos = start;
        }
        false
    }

    fn eat_zero(&mut self) -> bool {
        if self.current() == 0x30 && !is_decimal_digit(self.lookahead()) {
            self.last_int = 0.0;
            self.advance();
            return true;
        }
        false
    }

    fn eat_control_escape(&mut self) -> bool {
        let value = match self.current() {
            0x74 => 0x09,
            0x6E => 0x0A,
            0x76 => 0x0B,
            0x66 => 0x0C,
            0x72 => 0x0D,
            _ => return false,
        };
        self.last_int = value as f64;
        self.advance();
        true
    }

    fn eat_control_letter(&mut self) -> bool {
        let ch = self.current();
        if is_control_letter(ch) {
            self.last_int = (ch % 0x20) as f64;
            self.advance();
            return true;
        }
        false
    }

    fn eat_regexp_unicode_escape_sequence(&mut self, force_u: bool) -> R<bool> {
        let start = self.pos;
        let switch_u = force_u || self.switch_u;

        if self.eat(0x75) {
            if self.eat_fixed_hex_digits(4) {
                let lead = self.last_int;
                if switch_u && (0xD800 as f64..=0xDBFF as f64).contains(&lead) {
                    let lead_surrogate_end = self.pos;
                    if self.eat(0x5C) && self.eat(0x75) && self.eat_fixed_hex_digits(4) {
                        let trail = self.last_int;
                        if (0xDC00 as f64..=0xDFFF as f64).contains(&trail) {
                            self.last_int =
                                (lead - 0xD800 as f64) * 1024.0 + (trail - 0xDC00 as f64) + 65536.0;
                            return Ok(true);
                        }
                    }
                    self.pos = lead_surrogate_end;
                    self.last_int = lead;
                }
                return Ok(true);
            }
            if switch_u
                && self.eat(0x7B)
                && self.eat_hex_digits()
                && self.eat(0x7D)
                && (0.0..=0x10FFFF as f64).contains(&self.last_int)
            {
                return Ok(true);
            }
            if switch_u {
                return self.raise("Invalid unicode escape");
            }
            self.pos = start;
        }
        Ok(false)
    }

    fn eat_identity_escape(&mut self) -> bool {
        if self.switch_u {
            if self.eat_syntax_character() {
                return true;
            }
            if self.eat(0x2F) {
                self.last_int = 0x2F as f64;
                return true;
            }
            return false;
        }
        let ch = self.current();
        if ch != 0x63 && (!self.switch_n || ch != 0x6B) {
            self.last_int = ch as f64;
            self.advance();
            return true;
        }
        false
    }

    fn eat_decimal_escape(&mut self) -> bool {
        self.last_int = 0.0;
        let mut ch = self.current();
        if (0x31..=0x39).contains(&ch) {
            loop {
                self.last_int = 10.0 * self.last_int + (ch - 0x30) as f64;
                self.advance();
                ch = self.current();
                if !is_decimal_digit(ch) {
                    break;
                }
            }
            return true;
        }
        false
    }

    fn eat_character_class_escape(&mut self) -> R<u8> {
        let ch = self.current();
        if is_character_class_escape(ch) {
            self.last_int = -1.0;
            self.advance();
            return Ok(CHARSET_OK);
        }
        if self.switch_u && (ch == 0x50 || ch == 0x70) {
            let negate = ch == 0x50;
            self.last_int = -1.0;
            self.advance();
            if self.eat(0x7B) {
                let result = self.eat_unicode_property_value_expression()?;
                if result != CHARSET_NONE && self.eat(0x7D) {
                    if negate && result == CHARSET_STRING {
                        return self.raise("Invalid property name");
                    }
                    return Ok(result);
                }
            }
            return self.raise("Invalid property name");
        }
        Ok(CHARSET_NONE)
    }

    fn eat_unicode_property_value_expression(&mut self) -> R<u8> {
        let start = self.pos;
        if self.eat_unicode_property_name() && self.eat(0x3D) {
            let name = std::mem::take(&mut self.last_string);
            if self.eat_unicode_property_value() {
                self.validate_unicode_property_name_and_value(&name)?;
                return Ok(CHARSET_OK);
            }
        }
        self.pos = start;
        if self.eat_unicode_property_value() {
            return self.validate_unicode_property_name_or_value();
        }
        Ok(CHARSET_NONE)
    }

    fn validate_unicode_property_name_and_value(&self, name: &[u32]) -> R<()> {
        let value = &self.last_string;
        let table = if ascii_eq(name, "General_Category") || ascii_eq(name, "gc") {
            GENERAL_CATEGORY_VALUES
        } else if ascii_eq(name, "Script")
            || ascii_eq(name, "Script_Extensions")
            || ascii_eq(name, "sc")
            || ascii_eq(name, "scx")
        {
            SCRIPT_VALUES
        } else {
            return self.raise("Invalid property name");
        };
        if !in_table(table, value) {
            return self.raise("Invalid property value");
        }
        Ok(())
    }

    fn validate_unicode_property_name_or_value(&self) -> R<u8> {
        let v = &self.last_string;
        if in_table(BINARY_PROPERTIES, v) || in_table(GENERAL_CATEGORY_VALUES, v) {
            return Ok(CHARSET_OK);
        }
        if self.switch_v && in_table(BINARY_PROPERTIES_OF_STRINGS, v) {
            return Ok(CHARSET_STRING);
        }
        self.raise("Invalid property name")
    }

    fn eat_unicode_property_name(&mut self) -> bool {
        self.last_string.clear();
        loop {
            let ch = self.current();
            if !is_unicode_property_name_character(ch) {
                break;
            }
            self.last_string.push(ch as u32);
            self.advance();
        }
        !self.last_string.is_empty()
    }

    fn eat_unicode_property_value(&mut self) -> bool {
        self.last_string.clear();
        loop {
            let ch = self.current();
            if !is_unicode_property_value_character(ch) {
                break;
            }
            self.last_string.push(ch as u32);
            self.advance();
        }
        !self.last_string.is_empty()
    }

    fn eat_character_class(&mut self) -> R<bool> {
        if self.eat(0x5B) {
            let negate = self.eat(0x5E);
            let result = self.nest(if self.switch_v { CLASS_SET } else { 0 }, Self::class_contents)?;
            if !self.eat(0x5D) {
                return self.raise("Unterminated character class");
            }
            if negate && result == CHARSET_STRING {
                return self.raise("Negated character class may contain strings");
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn class_contents(&mut self) -> R<u8> {
        if self.current() == 0x5D {
            return Ok(CHARSET_OK);
        }
        if self.switch_v {
            return self.class_set_expression();
        }
        self.non_empty_class_ranges()?;
        Ok(CHARSET_OK)
    }

    fn non_empty_class_ranges(&mut self) -> R<()> {
        while self.eat_class_atom()? {
            let left = self.last_int;
            if self.eat(0x2D) && self.eat_class_atom()? {
                let right = self.last_int;
                if self.switch_u && (left == -1.0 || right == -1.0) {
                    return self.raise("Invalid character class");
                }
                if left != -1.0 && right != -1.0 && left > right {
                    return self.raise("Range out of order in character class");
                }
            }
        }
        Ok(())
    }

    fn eat_class_atom(&mut self) -> R<bool> {
        let start = self.pos;

        if self.eat(0x5C) {
            if self.eat_class_escape()? {
                return Ok(true);
            }
            if self.switch_u {
                let ch = self.current();
                if ch == 0x63 || is_octal_digit(ch) {
                    return self.raise("Invalid class escape");
                }
                return self.raise("Invalid escape");
            }
            self.pos = start;
        }

        let ch = self.current();
        // acorn also accepts end-of-input (-1) here without advancing, which
        // would loop forever; its tokenizer never hands over an unclosed
        // class, so stopping is equivalent for every reachable input.
        if ch != 0x5D && ch != -1 {
            self.last_int = ch as f64;
            self.advance();
            return Ok(true);
        }
        Ok(false)
    }

    fn eat_class_escape(&mut self) -> R<bool> {
        let start = self.pos;

        if self.eat(0x62) {
            self.last_int = 0x08 as f64;
            return Ok(true);
        }

        if self.switch_u && self.eat(0x2D) {
            self.last_int = 0x2D as f64;
            return Ok(true);
        }

        if !self.switch_u && self.eat(0x63) {
            if self.eat_class_control_letter() {
                return Ok(true);
            }
            self.pos = start;
        }

        Ok(self.eat_character_class_escape()? != CHARSET_NONE || self.eat_character_escape()?)
    }

    fn class_set_expression(&mut self) -> R<u8> {
        let mut result = CHARSET_OK;
        if self.eat_class_set_range()? {
        } else {
            let sub = self.eat_class_set_operand()?;
            if sub == CHARSET_NONE {
                return self.raise("Invalid character in character class");
            }
            if sub == CHARSET_STRING {
                result = CHARSET_STRING;
            }
            let start = self.pos;
            while self.eat_chars(&[0x26, 0x26]) {
                if self.current() != 0x26 {
                    let sub = self.eat_class_set_operand()?;
                    if sub != CHARSET_NONE {
                        if sub != CHARSET_STRING {
                            result = CHARSET_OK;
                        }
                        continue;
                    }
                }
                return self.raise("Invalid character in character class");
            }
            if start != self.pos {
                return Ok(result);
            }
            while self.eat_chars(&[0x2D, 0x2D]) {
                if self.eat_class_set_operand()? != CHARSET_NONE {
                    continue;
                }
                return self.raise("Invalid character in character class");
            }
            if start != self.pos {
                return Ok(result);
            }
        }
        loop {
            if self.eat_class_set_range()? {
                continue;
            }
            let sub = self.eat_class_set_operand()?;
            if sub == CHARSET_NONE {
                return Ok(result);
            }
            if sub == CHARSET_STRING {
                result = CHARSET_STRING;
            }
        }
    }

    fn eat_class_set_range(&mut self) -> R<bool> {
        let start = self.pos;
        if self.eat_class_set_character()? {
            let left = self.last_int;
            if self.eat(0x2D) && self.eat_class_set_character()? {
                let right = self.last_int;
                if left != -1.0 && right != -1.0 && left > right {
                    return self.raise("Range out of order in character class");
                }
                return Ok(true);
            }
            self.pos = start;
        }
        Ok(false)
    }

    fn eat_class_set_operand(&mut self) -> R<u8> {
        if self.eat_class_set_character()? {
            return Ok(CHARSET_OK);
        }
        let r = self.eat_class_string_disjunction()?;
        if r != CHARSET_NONE {
            return Ok(r);
        }
        self.eat_nested_class()
    }

    fn eat_nested_class(&mut self) -> R<u8> {
        let start = self.pos;
        if self.eat(0x5B) {
            let negate = self.eat(0x5E);
            let result = self.nest(CLASS_SET, Self::class_contents)?;
            if self.eat(0x5D) {
                if negate && result == CHARSET_STRING {
                    return self.raise("Negated character class may contain strings");
                }
                return Ok(result);
            }
            self.pos = start;
        }
        if self.eat(0x5C) {
            let result = self.eat_character_class_escape()?;
            if result != CHARSET_NONE {
                return Ok(result);
            }
            self.pos = start;
        }
        Ok(CHARSET_NONE)
    }

    fn eat_class_string_disjunction(&mut self) -> R<u8> {
        let start = self.pos;
        if self.eat_chars(&[0x5C, 0x71]) {
            if self.eat(0x7B) {
                let result = self.class_string_disjunction_contents()?;
                if self.eat(0x7D) {
                    return Ok(result);
                }
            } else {
                return self.raise("Invalid escape");
            }
            self.pos = start;
        }
        Ok(CHARSET_NONE)
    }

    fn class_string_disjunction_contents(&mut self) -> R<u8> {
        let mut result = self.class_string()?;
        while self.eat(0x7C) {
            if self.class_string()? == CHARSET_STRING {
                result = CHARSET_STRING;
            }
        }
        Ok(result)
    }

    fn class_string(&mut self) -> R<u8> {
        let mut count = 0usize;
        while self.eat_class_set_character()? {
            count += 1;
        }
        Ok(if count == 1 { CHARSET_OK } else { CHARSET_STRING })
    }

    fn eat_class_set_character(&mut self) -> R<bool> {
        let start = self.pos;
        if self.eat(0x5C) {
            if self.eat_character_escape()? || self.eat_class_set_reserved_punctuator() {
                return Ok(true);
            }
            if self.eat(0x62) {
                self.last_int = 0x08 as f64;
                return Ok(true);
            }
            self.pos = start;
            return Ok(false);
        }
        let ch = self.current();
        if ch < 0 || (ch == self.lookahead() && is_class_set_reserved_double_punctuator_character(ch)) {
            return Ok(false);
        }
        if is_class_set_syntax_character(ch) {
            return Ok(false);
        }
        self.advance();
        self.last_int = ch as f64;
        Ok(true)
    }

    fn eat_class_set_reserved_punctuator(&mut self) -> bool {
        let ch = self.current();
        if is_class_set_reserved_punctuator(ch) {
            self.last_int = ch as f64;
            self.advance();
            return true;
        }
        false
    }

    fn eat_class_control_letter(&mut self) -> bool {
        let ch = self.current();
        if is_decimal_digit(ch) || ch == 0x5F {
            self.last_int = (ch % 0x20) as f64;
            self.advance();
            return true;
        }
        false
    }

    fn eat_hex_escape_sequence(&mut self) -> R<bool> {
        let start = self.pos;
        if self.eat(0x78) {
            if self.eat_fixed_hex_digits(2) {
                return Ok(true);
            }
            if self.switch_u {
                return self.raise("Invalid escape");
            }
            self.pos = start;
        }
        Ok(false)
    }

    fn eat_decimal_digits(&mut self) -> bool {
        let start = self.pos;
        self.last_int = 0.0;
        loop {
            let ch = self.current();
            if !is_decimal_digit(ch) {
                break;
            }
            self.last_int = 10.0 * self.last_int + (ch - 0x30) as f64;
            self.advance();
        }
        self.pos != start
    }

    fn eat_hex_digits(&mut self) -> bool {
        let start = self.pos;
        self.last_int = 0.0;
        loop {
            let ch = self.current();
            if !is_hex_digit(ch) {
                break;
            }
            self.last_int = 16.0 * self.last_int + hex_to_int(ch);
            self.advance();
        }
        self.pos != start
    }

    fn eat_legacy_octal_escape_sequence(&mut self) -> bool {
        if self.eat_octal_digit() {
            let n1 = self.last_int;
            if self.eat_octal_digit() {
                let n2 = self.last_int;
                if n1 <= 3.0 && self.eat_octal_digit() {
                    self.last_int = n1 * 64.0 + n2 * 8.0 + self.last_int;
                } else {
                    self.last_int = n1 * 8.0 + n2;
                }
            } else {
                self.last_int = n1;
            }
            return true;
        }
        false
    }

    fn eat_octal_digit(&mut self) -> bool {
        let ch = self.current();
        if is_octal_digit(ch) {
            self.last_int = (ch - 0x30) as f64;
            self.advance();
            return true;
        }
        self.last_int = 0.0;
        false
    }

    fn eat_fixed_hex_digits(&mut self, length: usize) -> bool {
        let start = self.pos;
        self.last_int = 0.0;
        for _ in 0..length {
            let ch = self.current();
            if !is_hex_digit(ch) {
                self.pos = start;
                return false;
            }
            self.last_int = 16.0 * self.last_int + hex_to_int(ch);
            self.advance();
        }
        true
    }
}

const BINARY_PROPERTIES: &[&str] = &[
    "ASCII",
    "ASCII_Hex_Digit",
    "AHex",
    "Alphabetic",
    "Alpha",
    "Any",
    "Assigned",
    "Bidi_Control",
    "Bidi_C",
    "Bidi_Mirrored",
    "Bidi_M",
    "Case_Ignorable",
    "CI",
    "Cased",
    "Changes_When_Casefolded",
    "CWCF",
    "Changes_When_Casemapped",
    "CWCM",
    "Changes_When_Lowercased",
    "CWL",
    "Changes_When_NFKC_Casefolded",
    "CWKCF",
    "Changes_When_Titlecased",
    "CWT",
    "Changes_When_Uppercased",
    "CWU",
    "Dash",
    "Default_Ignorable_Code_Point",
    "DI",
    "Deprecated",
    "Dep",
    "Diacritic",
    "Dia",
    "Emoji",
    "Emoji_Component",
    "Emoji_Modifier",
    "Emoji_Modifier_Base",
    "Emoji_Presentation",
    "Extender",
    "Ext",
    "Grapheme_Base",
    "Gr_Base",
    "Grapheme_Extend",
    "Gr_Ext",
    "Hex_Digit",
    "Hex",
    "IDS_Binary_Operator",
    "IDSB",
    "IDS_Trinary_Operator",
    "IDST",
    "ID_Continue",
    "IDC",
    "ID_Start",
    "IDS",
    "Ideographic",
    "Ideo",
    "Join_Control",
    "Join_C",
    "Logical_Order_Exception",
    "LOE",
    "Lowercase",
    "Lower",
    "Math",
    "Noncharacter_Code_Point",
    "NChar",
    "Pattern_Syntax",
    "Pat_Syn",
    "Pattern_White_Space",
    "Pat_WS",
    "Quotation_Mark",
    "QMark",
    "Radical",
    "Regional_Indicator",
    "RI",
    "Sentence_Terminal",
    "STerm",
    "Soft_Dotted",
    "SD",
    "Terminal_Punctuation",
    "Term",
    "Unified_Ideograph",
    "UIdeo",
    "Uppercase",
    "Upper",
    "Variation_Selector",
    "VS",
    "White_Space",
    "space",
    "XID_Continue",
    "XIDC",
    "XID_Start",
    "XIDS",
    "Extended_Pictographic",
    "EBase",
    "EComp",
    "EMod",
    "EPres",
    "ExtPict",
];
const GENERAL_CATEGORY_VALUES: &[&str] = &[
    "Cased_Letter",
    "LC",
    "Close_Punctuation",
    "Pe",
    "Connector_Punctuation",
    "Pc",
    "Control",
    "Cc",
    "cntrl",
    "Currency_Symbol",
    "Sc",
    "Dash_Punctuation",
    "Pd",
    "Decimal_Number",
    "Nd",
    "digit",
    "Enclosing_Mark",
    "Me",
    "Final_Punctuation",
    "Pf",
    "Format",
    "Cf",
    "Initial_Punctuation",
    "Pi",
    "Letter",
    "L",
    "Letter_Number",
    "Nl",
    "Line_Separator",
    "Zl",
    "Lowercase_Letter",
    "Ll",
    "Mark",
    "M",
    "Combining_Mark",
    "Math_Symbol",
    "Sm",
    "Modifier_Letter",
    "Lm",
    "Modifier_Symbol",
    "Sk",
    "Nonspacing_Mark",
    "Mn",
    "Number",
    "N",
    "Open_Punctuation",
    "Ps",
    "Other",
    "C",
    "Other_Letter",
    "Lo",
    "Other_Number",
    "No",
    "Other_Punctuation",
    "Po",
    "Other_Symbol",
    "So",
    "Paragraph_Separator",
    "Zp",
    "Private_Use",
    "Co",
    "Punctuation",
    "P",
    "punct",
    "Separator",
    "Z",
    "Space_Separator",
    "Zs",
    "Spacing_Mark",
    "Mc",
    "Surrogate",
    "Cs",
    "Symbol",
    "S",
    "Titlecase_Letter",
    "Lt",
    "Unassigned",
    "Cn",
    "Uppercase_Letter",
    "Lu",
];
const SCRIPT_VALUES: &[&str] = &[
    "Adlam",
    "Adlm",
    "Ahom",
    "Anatolian_Hieroglyphs",
    "Hluw",
    "Arabic",
    "Arab",
    "Armenian",
    "Armn",
    "Avestan",
    "Avst",
    "Balinese",
    "Bali",
    "Bamum",
    "Bamu",
    "Bassa_Vah",
    "Bass",
    "Batak",
    "Batk",
    "Bengali",
    "Beng",
    "Bhaiksuki",
    "Bhks",
    "Bopomofo",
    "Bopo",
    "Brahmi",
    "Brah",
    "Braille",
    "Brai",
    "Buginese",
    "Bugi",
    "Buhid",
    "Buhd",
    "Canadian_Aboriginal",
    "Cans",
    "Carian",
    "Cari",
    "Caucasian_Albanian",
    "Aghb",
    "Chakma",
    "Cakm",
    "Cham",
    "Cham",
    "Cherokee",
    "Cher",
    "Common",
    "Zyyy",
    "Coptic",
    "Copt",
    "Qaac",
    "Cuneiform",
    "Xsux",
    "Cypriot",
    "Cprt",
    "Cyrillic",
    "Cyrl",
    "Deseret",
    "Dsrt",
    "Devanagari",
    "Deva",
    "Duployan",
    "Dupl",
    "Egyptian_Hieroglyphs",
    "Egyp",
    "Elbasan",
    "Elba",
    "Ethiopic",
    "Ethi",
    "Georgian",
    "Geor",
    "Glagolitic",
    "Glag",
    "Gothic",
    "Goth",
    "Grantha",
    "Gran",
    "Greek",
    "Grek",
    "Gujarati",
    "Gujr",
    "Gurmukhi",
    "Guru",
    "Han",
    "Hani",
    "Hangul",
    "Hang",
    "Hanunoo",
    "Hano",
    "Hatran",
    "Hatr",
    "Hebrew",
    "Hebr",
    "Hiragana",
    "Hira",
    "Imperial_Aramaic",
    "Armi",
    "Inherited",
    "Zinh",
    "Qaai",
    "Inscriptional_Pahlavi",
    "Phli",
    "Inscriptional_Parthian",
    "Prti",
    "Javanese",
    "Java",
    "Kaithi",
    "Kthi",
    "Kannada",
    "Knda",
    "Katakana",
    "Kana",
    "Kayah_Li",
    "Kali",
    "Kharoshthi",
    "Khar",
    "Khmer",
    "Khmr",
    "Khojki",
    "Khoj",
    "Khudawadi",
    "Sind",
    "Lao",
    "Laoo",
    "Latin",
    "Latn",
    "Lepcha",
    "Lepc",
    "Limbu",
    "Limb",
    "Linear_A",
    "Lina",
    "Linear_B",
    "Linb",
    "Lisu",
    "Lisu",
    "Lycian",
    "Lyci",
    "Lydian",
    "Lydi",
    "Mahajani",
    "Mahj",
    "Malayalam",
    "Mlym",
    "Mandaic",
    "Mand",
    "Manichaean",
    "Mani",
    "Marchen",
    "Marc",
    "Masaram_Gondi",
    "Gonm",
    "Meetei_Mayek",
    "Mtei",
    "Mende_Kikakui",
    "Mend",
    "Meroitic_Cursive",
    "Merc",
    "Meroitic_Hieroglyphs",
    "Mero",
    "Miao",
    "Plrd",
    "Modi",
    "Mongolian",
    "Mong",
    "Mro",
    "Mroo",
    "Multani",
    "Mult",
    "Myanmar",
    "Mymr",
    "Nabataean",
    "Nbat",
    "New_Tai_Lue",
    "Talu",
    "Newa",
    "Newa",
    "Nko",
    "Nkoo",
    "Nushu",
    "Nshu",
    "Ogham",
    "Ogam",
    "Ol_Chiki",
    "Olck",
    "Old_Hungarian",
    "Hung",
    "Old_Italic",
    "Ital",
    "Old_North_Arabian",
    "Narb",
    "Old_Permic",
    "Perm",
    "Old_Persian",
    "Xpeo",
    "Old_South_Arabian",
    "Sarb",
    "Old_Turkic",
    "Orkh",
    "Oriya",
    "Orya",
    "Osage",
    "Osge",
    "Osmanya",
    "Osma",
    "Pahawh_Hmong",
    "Hmng",
    "Palmyrene",
    "Palm",
    "Pau_Cin_Hau",
    "Pauc",
    "Phags_Pa",
    "Phag",
    "Phoenician",
    "Phnx",
    "Psalter_Pahlavi",
    "Phlp",
    "Rejang",
    "Rjng",
    "Runic",
    "Runr",
    "Samaritan",
    "Samr",
    "Saurashtra",
    "Saur",
    "Sharada",
    "Shrd",
    "Shavian",
    "Shaw",
    "Siddham",
    "Sidd",
    "SignWriting",
    "Sgnw",
    "Sinhala",
    "Sinh",
    "Sora_Sompeng",
    "Sora",
    "Soyombo",
    "Soyo",
    "Sundanese",
    "Sund",
    "Syloti_Nagri",
    "Sylo",
    "Syriac",
    "Syrc",
    "Tagalog",
    "Tglg",
    "Tagbanwa",
    "Tagb",
    "Tai_Le",
    "Tale",
    "Tai_Tham",
    "Lana",
    "Tai_Viet",
    "Tavt",
    "Takri",
    "Takr",
    "Tamil",
    "Taml",
    "Tangut",
    "Tang",
    "Telugu",
    "Telu",
    "Thaana",
    "Thaa",
    "Thai",
    "Thai",
    "Tibetan",
    "Tibt",
    "Tifinagh",
    "Tfng",
    "Tirhuta",
    "Tirh",
    "Ugaritic",
    "Ugar",
    "Vai",
    "Vaii",
    "Warang_Citi",
    "Wara",
    "Yi",
    "Yiii",
    "Zanabazar_Square",
    "Zanb",
    "Dogra",
    "Dogr",
    "Gunjala_Gondi",
    "Gong",
    "Hanifi_Rohingya",
    "Rohg",
    "Makasar",
    "Maka",
    "Medefaidrin",
    "Medf",
    "Old_Sogdian",
    "Sogo",
    "Sogdian",
    "Sogd",
    "Elymaic",
    "Elym",
    "Nandinagari",
    "Nand",
    "Nyiakeng_Puachue_Hmong",
    "Hmnp",
    "Wancho",
    "Wcho",
    "Chorasmian",
    "Chrs",
    "Diak",
    "Dives_Akuru",
    "Khitan_Small_Script",
    "Kits",
    "Yezi",
    "Yezidi",
    "Cypro_Minoan",
    "Cpmn",
    "Old_Uyghur",
    "Ougr",
    "Tangsa",
    "Tnsa",
    "Toto",
    "Vithkuqi",
    "Vith",
    "Gara",
    "Garay",
    "Gukh",
    "Gurung_Khema",
    "Hrkt",
    "Katakana_Or_Hiragana",
    "Kawi",
    "Kirat_Rai",
    "Krai",
    "Nag_Mundari",
    "Nagm",
    "Ol_Onal",
    "Onao",
    "Sunu",
    "Sunuwar",
    "Todhri",
    "Todr",
    "Tulu_Tigalari",
    "Tutg",
    "Unknown",
    "Zzzz",
];
const BINARY_PROPERTIES_OF_STRINGS: &[&str] = &[
    "Basic_Emoji",
    "Emoji_Keycap_Sequence",
    "RGI_Emoji_Modifier_Sequence",
    "RGI_Emoji_Flag_Sequence",
    "RGI_Emoji_Tag_Sequence",
    "RGI_Emoji_ZWJ_Sequence",
    "RGI_Emoji",
];

#[cfg(test)]
mod tests {
    use super::validate;

    fn check(pattern: &str, flags: &str) -> Result<(), String> {
        let p: Vec<u16> = pattern.encode_utf16().collect();
        let f: Vec<u16> = flags.encode_utf16().collect();
        validate(&p, &f, u64::MAX).map_err(|invalid| match invalid {
            super::Invalid::Syntax(message) => message,
            super::Invalid::TooDeep => "too deep".to_owned(),
        })
    }

    const CASES: &[(&str, &str, Option<&str>)] = &[
        ("(a", "", Some("Invalid regular expression: /(a/: Unterminated group")),
        ("a", "gg", Some("Duplicate regular expression flag")),
        ("a", "x", Some("Invalid regular expression flag")),
        ("a", "uv", Some("Invalid regular expression flag")),
        ("a", "gimsydv", None),
        ("a", "dgimsuy", None),
        ("(?<n>a)\\k<n>", "", None),
        ("(?<n>a)(?<n>b)", "", Some("Invalid regular expression: /(?<n>a)(?<n>b)/: Duplicate capture group name")),
        ("(?<n>a)|(?<n>b)", "", None),
        ("((?<n>a)|b)(?<n>c)", "", Some("Invalid regular expression: /((?<n>a)|b)(?<n>c)/: Duplicate capture group name")),
        ("\\k<n>", "", None),
        ("\\k<n>", "u", Some("Invalid regular expression: /\\k<n>/: Invalid named capture referenced")),
        ("\\k<n>(?<m>x)", "", Some("Invalid regular expression: /\\k<n>(?<m>x)/: Invalid named capture referenced")),
        ("\\k", "", None),
        ("(?<=a)b(?<!c)", "", None),
        ("(?<=a)*", "", Some("Invalid regular expression: /(?<=a)*/: Nothing to repeat")),
        ("(?=a)*", "", None),
        ("(?=a)*", "u", Some("Invalid regular expression: /(?=a)*/: Invalid quantifier")),
        ("[[a-z]&&[aeiou]]", "v", None),
        ("[[a-z]--[aeiou]]", "v", None),
        ("[a&&&b]", "v", Some("Invalid regular expression: /[a&&&b]/: Invalid character in character class")),
        ("[a&&]", "v", Some("Invalid regular expression: /[a&&]/: Invalid character in character class")),
        ("[^\\p{RGI_Emoji}]", "v", Some("Invalid regular expression: /[^\\p{RGI_Emoji}]/: Negated character class may contain strings")),
        ("\\p{RGI_Emoji}", "u", Some("Invalid regular expression: /\\p{RGI_Emoji}/: Invalid property name")),
        ("\\p{Script=Greek}", "u", None),
        ("\\p{Script=Greekz}", "u", Some("Invalid regular expression: /\\p{Script=Greekz}/: Invalid property value")),
        ("\\p{Foo=Greek}", "u", Some("Invalid regular expression: /\\p{Foo=Greek}/: Invalid property name")),
        ("\\p{Foo}", "u", Some("Invalid regular expression: /\\p{Foo}/: Invalid property name")),
        ("\\p{L}", "u", None),
        ("\\p{L}", "", None),
        ("\\p", "u", Some("Invalid regular expression: /\\p/: Invalid property name")),
        ("a{2,1}", "", Some("Invalid regular expression: /a{2,1}/: numbers out of order in {} quantifier")),
        ("a{2,1}", "u", Some("Invalid regular expression: /a{2,1}/: numbers out of order in {} quantifier")),
        ("+", "", Some("Invalid regular expression: /+/: Nothing to repeat")),
        ("a**", "", Some("Invalid regular expression: /a**/: Nothing to repeat")),
        ("{", "", None),
        ("{", "u", Some("Invalid regular expression: /{/: Lone quantifier brackets")),
        ("a{", "u", Some("Invalid regular expression: /a{/: Incomplete quantifier")),
        ("a{1", "", None),
        ("}", "u", Some("Invalid regular expression: /}/: Lone quantifier brackets")),
        ("]", "u", Some("Invalid regular expression: /]/: Lone quantifier brackets")),
        (")", "", Some("Invalid regular expression: /)/: Unmatched ')'")),
        ("\\1", "", None),
        ("\\1", "u", Some("Invalid regular expression: /\\1/: Invalid escape")),
        ("(a)\\2", "u", Some("Invalid regular expression: /(a)\\2/: Invalid escape")),
        ("\\101\\8", "", None),
        ("\\101", "u", Some("Invalid regular expression: /\\101/: Invalid escape")),
        ("\\08", "u", Some("Invalid regular expression: /\\08/: Invalid escape")),
        ("[b-a]", "", Some("Invalid regular expression: /[b-a]/: Range out of order in character class")),
        ("[\\w-a]", "", None),
        ("[\\w-a]", "u", Some("Invalid regular expression: /[\\w-a]/: Invalid character class")),
        ("\\u{110000}", "u", Some("Invalid regular expression: /\\u{110000}/: Invalid unicode escape")),
        ("\\u{10FFFF}", "u", None),
        ("\\c", "u", Some("Invalid regular expression: /\\c/: Invalid unicode escape")),
        ("\\c1", "", None),
        ("[\\c1]", "", None),
        ("(?i-i:a)", "", Some("Invalid regular expression: /(?i-i:a)/: Duplicate regular expression modifiers")),
        ("(?ii:a)", "", Some("Invalid regular expression: /(?ii:a)/: Duplicate regular expression modifiers")),
        ("(?-:a)", "", Some("Invalid regular expression: /(?-:a)/: Invalid regular expression modifiers")),
        ("(?x:a)", "", Some("Invalid regular expression: /(?x:a)/: Invalid group")),
        ("(?<1a>x)", "", Some("Invalid regular expression: /(?<1a>x)/: Invalid capture group name")),
        ("(?<a\\u0062>x)\\k<ab>", "", None),
        ("(?<\\u{1d4d0}>x)", "", None),
        ("\\q{a}", "v", Some("Invalid regular expression: /\\q{a}/: Invalid escape")),
        ("[\\q{a|bc}]", "v", None),
        ("[^\\q{a|bc}]", "v", Some("Invalid regular expression: /[^\\q{a|bc}]/: Negated character class may contain strings")),
        ("[\\q]", "v", Some("Invalid regular expression: /[\\q]/: Invalid escape")),
        ("[(]", "v", Some("Invalid regular expression: /[(]/: Invalid character in character class")),
        ("\\-", "u", Some("Invalid regular expression: /\\-/: Invalid escape")),
        ("[\\-]", "u", None),
        ("a|*", "", Some("Invalid regular expression: /a|*/: Nothing to repeat")),
        ("\\/", "u", None),
        ("\\a", "u", Some("Invalid regular expression: /\\a/: Invalid escape")),
        ("[\\d-z]", "v", Some("Invalid regular expression: /[\\d-z]/: Unterminated character class")),
    ];

    #[test]
    fn matches_acorn() {
        for &(pattern, flags, expected) in CASES {
            let got = check(pattern, flags).err();
            assert_eq!(got.as_deref(), expected, "/{pattern}/{flags}");
        }
    }
}
