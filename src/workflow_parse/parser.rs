use std::collections::{HashMap, HashSet};

use super::ident::{is_identifier_char, is_identifier_start};
use super::lexer::{contains_line_break, skip_white_space, Ctx, Tt};

pub(super) enum Fail {
    Raise { pos: usize, message: String },
    InvalidTemplateEscape,
    Overflow,
}

pub(super) type PResult<T> = Result<T, Fail>;

/// How deep a script may nest. 2.1.346 refuses a script that nests deeper
/// than its stack holds, with its own message (@82630479). Each nesting level
/// charges its construct's share of this budget, measured as the deepest
/// script of that construct alone 2.1.346 reads (paired `Workflow` calls):
/// one level more is refused, and mixed nesting adds up as stack frames do.
pub(super) const BUDGET: u64 = 1 << 40;
/// A statement costs little: 2.1.346 reads `if(1)` chains 100 975 deep, the
/// innermost statement under them included. The `return` holding each
/// measured construct is one.
const STATEMENT: u64 = BUDGET / 100_976;

/// The charge per level of a construct 2.1.346 reads at most `depth` deep
/// under a `return`.
pub(super) const fn per_level(depth: u64) -> u64 {
    (BUDGET - STATEMENT) / depth
}

const PAREN: u64 = per_level(8909);
/// 2.1.346 reads `return [[…]]` and `throw [[…]]` 11 651 deep, but an array
/// under any other statement (`[[…]];`, `[[a]] = 1`, `let x = [[…]]`,
/// `if(1)[[…]]`, `x:[[…]]`) only 11 650 deep: a list level is the smallest
/// charge that leaves 11 651 of them no room under a statement, and the
/// statements that take an argument cost that much less (`ARGUMENT_STATEMENT`).
const LIST: u64 = per_level(11651) + 1;
/// `return` and `throw`: a statement less what 11 651 list levels overrun the
/// budget by. No other measured construct's depth moves with it.
const ARGUMENT_STATEMENT: u64 = STATEMENT - (11651 * LIST - (BUDGET - STATEMENT));
/// A call's arguments are a list; the call adds the rest of its level.
const CALL: u64 = per_level(7971) - LIST;
const MEMBER: u64 = per_level(9771);
const PREFIX: u64 = per_level(60585);
const EXPONENT: u64 = per_level(43275);
const AWAIT: u64 = per_level(43275);
const CONDITIONAL: u64 = per_level(43275);
const ASSIGN: u64 = per_level(60584);
const NEW: u64 = per_level(100974);
const PATTERN: u64 = per_level(33660);
const CLASS: u64 = per_level(21637);
/// `a => a => …`
const ARROW: u64 = per_level(11219);
/// What a parenthesized parameter list adds: `() => () => …` reads 8655 deep.
const ARROW_PARAMS: u64 = per_level(8655) - ARROW;
/// `function (a = function (a = …`, 11651 deep with the innermost body's block.
const FUNCTION: u64 = (BUDGET - STATEMENT - BLOCK) / 11651;
/// What a function charges while its body is read. Functions declared one
/// inside another around an array, 2.1.346's deepest reads: 1 → 11 650,
/// 2 → 11 649, 5 → 11 647, 10 → 11 644, 20 → 11 637, 40 → 11 623,
/// 80 → 11 595; the ten-deep reading bounds it most closely.
const FUNCTION_BODY: u64 = (BUDGET - STATEMENT - 11644 * LIST) / 10 - STATEMENT - BLOCK;
/// The rest of a function's level, charged while its parameters are read.
const FUNCTION_PARAMS: u64 = FUNCTION - FUNCTION_BODY;
/// `import(import(…`
const IMPORT: u64 = per_level(14425);
const OBJECT: u64 = per_level(10445);
const TEMPLATE: u64 = per_level(9771);
/// Blocks were measured as statements: `{` costs its statement and its block.
const BLOCK: u64 = BUDGET / 75739 - STATEMENT;

const SCOPE_TOP: u32 = 1;
const SCOPE_FUNCTION: u32 = 2;
const SCOPE_ASYNC: u32 = 4;
const SCOPE_GENERATOR: u32 = 8;
const SCOPE_ARROW: u32 = 16;
const SCOPE_SIMPLE_CATCH: u32 = 32;
const SCOPE_SUPER: u32 = 64;
const SCOPE_DIRECT_SUPER: u32 = 128;
const SCOPE_CLASS_STATIC_BLOCK: u32 = 256;
const SCOPE_CLASS_FIELD_INIT: u32 = 512;
const SCOPE_VAR: u32 = SCOPE_TOP | SCOPE_FUNCTION | SCOPE_CLASS_STATIC_BLOCK;

fn function_flags(is_async: bool, generator: bool) -> u32 {
    SCOPE_FUNCTION | if is_async { SCOPE_ASYNC } else { 0 } | if generator { SCOPE_GENERATOR } else { 0 }
}

const FUNC_STATEMENT: u32 = 1;
const FUNC_HANGING_STATEMENT: u32 = 2;
const FUNC_NULLABLE_ID: u32 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Bind { None, Var, Lexical, SimpleCatch, Outside }

#[derive(Clone, Copy, PartialEq, Eq)]
enum ForInit { No, Yes, Await }

impl ForInit {
    fn truthy(self) -> bool { self != ForInit::No }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClassKind { Statement, Expression, NullableId }

#[derive(Clone)]
pub(super) struct Node {
    start: usize,
    end: usize,
    kind: Kind,
}

#[derive(Clone)]
enum Kind {
    Identifier(String),
    PrivateIdentifier(String),
    Literal(Option<Vec<u16>>),
    Super,
    ObjectExpression(Vec<Node>),
    ObjectPattern(Vec<Node>),
    ArrayExpression(Vec<Option<Node>>),
    ArrayPattern(Vec<Option<Node>>),
    Property(Box<Prop>),
    SpreadElement(Box<Node>),
    RestElement(Box<Node>),
    AssignmentExpression { eq: bool, left: Box<Node> },
    AssignmentPattern(Box<Node>),
    MemberExpression { optional: bool, private: bool },
    CallExpression { optional: bool },
    ChainExpression(Box<Node>),
    ArrowFunctionExpression,
    FunctionExpression(Vec<Node>),
    VariableDeclaration(Vec<(Node, bool)>),
    Declaration(Option<Box<Node>>),
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PropKind { Init, Get, Set }

#[derive(Clone)]
struct Prop {
    key: Node,
    value: Option<Node>,
    kind: PropKind,
    method: bool,
    shorthand: bool,
    computed: bool,
}

impl Node {
    fn name(&self) -> Option<&str> {
        match &self.kind { Kind::Identifier(name) => Some(name), _ => None }
    }
    fn is_identifier(&self) -> bool { matches!(self.kind, Kind::Identifier(_)) }
    fn is_optional(&self) -> bool {
        matches!(self.kind, Kind::MemberExpression { optional: true, .. } | Kind::CallExpression { optional: true })
    }
    fn export_name(&self) -> String {
        match &self.kind {
            Kind::Identifier(name) => name.clone(),
            Kind::Literal(Some(value)) => String::from_utf16_lossy(value),
            _ => String::new(),
        }
    }
}

#[derive(Default)]
struct DestructuringErrors {
    shorthand_assign: i64,
    trailing_comma: i64,
    parenthesized_assign: i64,
    parenthesized_bind: i64,
    double_proto: i64,
}

impl DestructuringErrors {
    fn new() -> Self {
        DestructuringErrors { shorthand_assign: -1, trailing_comma: -1, parenthesized_assign: -1, parenthesized_bind: -1, double_proto: -1 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LabelKind { Loop, Switch }

struct Label {
    name: Option<String>,
    kind: Option<LabelKind>,
    statement_start: Option<usize>,
}

const LOOP_LABEL: fn() -> Label = || Label { name: None, kind: Some(LabelKind::Loop), statement_start: None };
const SWITCH_LABEL: fn() -> Label = || Label { name: None, kind: Some(LabelKind::Switch), statement_start: None };

struct Scope {
    flags: u32,
    var: Vec<String>,
    lexical: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrivateName { Plain, InstanceGet, InstanceSet, StaticGet, StaticSet }

struct PrivateScope {
    declared: HashMap<String, PrivateName>,
    used: Vec<(String, usize)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ElementKind { Method, Get, Set, Constructor, Field, StaticBlock }

struct ClassElement {
    start: usize,
    kind: ElementKind,
    is_static: bool,
    computed: bool,
    key: Option<Node>,
}

enum Subscript { Same(Node), New(Node) }

pub(super) struct Parser {
    pub(super) input: Vec<u16>,
    pub(super) pos: usize,
    pub(super) ty: Tt,
    pub(super) value: String,
    pub(super) str_value: Vec<u16>,
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) last_tok_start: usize,
    pub(super) last_tok_end: usize,
    pub(super) context: Vec<Ctx>,
    pub(super) expr_allowed: bool,
    pub(super) contains_esc: bool,
    pub(super) in_template_element: bool,
    potential_arrow_at: Option<usize>,
    potential_arrow_in_for_await: bool,
    yield_pos: usize,
    await_pos: usize,
    await_ident_pos: usize,
    labels: Vec<Label>,
    undefined_exports: Vec<(String, usize)>,
    scope_stack: Vec<Scope>,
    private_name_stack: Vec<PrivateScope>,
    depth: u64,
    /// Depth the launch wrapper's own frames hold, granted on top of the
    /// budget so its body reads as deep as the checked script.
    allowance: u64,
    pub(super) first_statement_end: Option<usize>,
    pub(super) instrument: Option<Instrument>,
    label_ident: bool,
    method_name: Option<String>,
}

#[derive(Default)]
pub(super) struct Instrument {
    pub(super) inserts: Vec<(usize, &'static str)>,
    pub(super) refusal: Option<String>,
    pub(super) await_using: bool,
    pub(super) functions: Vec<(usize, usize, Option<String>)>,
    pub(super) lowering: Vec<Lowering>,
    pub(super) replaces: Vec<(usize, &'static str)>,
    pub(super) compile_error: Option<String>,
    pub(super) fn_ends: Vec<usize>,
    fn_stack: Vec<usize>,
    containers: Vec<Container>,
    declarators: Vec<Declarator>,
    for_using: Option<(usize, Vec<Declarator>)>,
    next_env: usize,
    calls: HashMap<(usize, usize), usize>,
    tail_parts: HashMap<(usize, usize), Vec<(usize, usize)>>,
    pub(super) tails: Vec<usize>,
}

pub(super) struct Lowering {
    pub(super) pos: usize,
    pub(super) text: String,
    pub(super) close: bool,
    pub(super) target: Target,
}

#[derive(Clone, Copy)]
pub(super) enum Target {
    None,
    At(usize),
    FunctionEnd(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContainerKind { Block, Case }

struct Container {
    kind: ContainerKind,
    start: usize,
    function: usize,
    usings: Vec<(usize, Vec<Declarator>)>,
}

type Declarator = ((usize, usize), Option<(usize, usize)>);

fn is_keyword(name: &str) -> bool {
    matches!(name, "break" | "case" | "catch" | "continue" | "debugger" | "default" | "do" | "else" | "finally"
        | "for" | "function" | "if" | "return" | "switch" | "throw" | "try" | "var" | "while" | "with" | "null"
        | "true" | "false" | "instanceof" | "typeof" | "void" | "delete" | "new" | "in" | "this" | "const"
        | "class" | "extends" | "export" | "import" | "super")
}

fn is_reserved_strict(name: &str) -> bool {
    matches!(name, "enum" | "await" | "implements" | "interface" | "let" | "package" | "private" | "protected"
        | "public" | "static" | "yield")
}

fn is_reserved_strict_bind(name: &str) -> bool {
    is_reserved_strict(name) || name == "eval" || name == "arguments"
}

fn contains_lone_surrogate(value: &[u16]) -> bool {
    char::decode_utf16(value.iter().copied()).any(|c| c.is_err())
}

impl Parser {
    pub(super) fn new(source: &str) -> Parser {
        let mut parser = Parser {
            input: source.encode_utf16().collect(),
            pos: 0,
            ty: Tt::Eof,
            value: String::new(),
            str_value: Vec::new(),
            start: 0,
            end: 0,
            last_tok_start: 0,
            last_tok_end: 0,
            context: vec![Ctx::BStat],
            expr_allowed: true,
            contains_esc: false,
            in_template_element: false,
            potential_arrow_at: None,
            potential_arrow_in_for_await: false,
            yield_pos: 0,
            await_pos: 0,
            await_ident_pos: 0,
            labels: Vec::new(),
            undefined_exports: Vec::new(),
            scope_stack: vec![Scope { flags: SCOPE_TOP, var: Vec::new(), lexical: Vec::new() }],
            private_name_stack: Vec::new(),
            depth: 0,
            allowance: 0,
            first_statement_end: None,
            instrument: None,
            label_ident: false,
            method_name: None,
        };
        if parser.input.starts_with(&[35, 33]) { parser.skip_line_comment(2); }
        parser
    }

    pub(super) fn parse(&mut self) -> PResult<()> {
        self.next_token()?;
        let mut exports = HashSet::new();
        while self.ty != Tt::Eof {
            let statement = self.parse_statement(false, true, Some(&mut exports))?;
            self.first_statement_end.get_or_insert(statement.end);
        }
        if let Some((name, start)) = self.undefined_exports.first() {
            return self.raise(*start, format!("Export '{name}' is not defined"));
        }
        Ok(())
    }

    fn wrap_range(&mut self, start: usize, end: usize, open: &'static str) {
        if let Some(instrument) = &mut self.instrument {
            instrument.inserts.push((start, open));
            instrument.inserts.push((end, "))"));
        }
    }

    fn refuse(&mut self, message: impl FnOnce() -> String) {
        if let Some(instrument) = &mut self.instrument {
            if instrument.refusal.is_none() { instrument.refusal = Some(message()); }
        }
    }

    fn check_reserved_name(&mut self, name: &str) {
        if name.starts_with("__wRg$") { self.refuse(|| format!("Identifier '{name}' is reserved.")); }
    }

    fn enclosing_function_flags(&self) -> Option<u32> {
        self.scope_stack.iter().rev().map(|scope| scope.flags).find(|flags| flags & SCOPE_FUNCTION != 0)
    }

    fn note_function(&mut self, start: usize) {
        let end = self.last_tok_end;
        if let Some(instrument) = &mut self.instrument { instrument.functions.push((start, end, None)); }
    }

    fn note_tail_part(&mut self, node: &Node, parts: Vec<(usize, usize)>) {
        if let Some(instrument) = &mut self.instrument { instrument.tail_parts.insert((node.start, node.end), parts); }
    }

    fn note_tail(&mut self, expr: &Node) {
        let Some(instrument) = &mut self.instrument else { return };
        let mut pending = vec![(expr.start, expr.end)];
        while let Some(range) = pending.pop() {
            if let Some(&paren) = instrument.calls.get(&range) { instrument.tails.push(paren); }
            else if let Some(parts) = instrument.tail_parts.get(&range) { pending.extend(parts.iter().copied()); }
        }
    }

    fn symbol_method_name(&self, key: &Node, computed: bool) -> Option<String> {
        if self.instrument.is_none() || !computed || !matches!(key.kind, Kind::MemberExpression { private: false, optional: false }) { return None; }
        let text = String::from_utf16_lossy(&self.input[key.start..key.end]);
        let member = text.strip_prefix("Symbol.")?;
        (!member.is_empty() && member.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')).then(|| format!("[{text}]"))
    }

    fn enter_function(&mut self) {
        if let Some(instrument) = &mut self.instrument {
            instrument.fn_stack.push(instrument.fn_ends.len());
            instrument.fn_ends.push(0);
        }
    }

    fn exit_function(&mut self) {
        let end = self.last_tok_end;
        if let Some(instrument) = &mut self.instrument {
            if let Some(id) = instrument.fn_stack.pop() { instrument.fn_ends[id] = end; }
        }
    }

    fn enter_container(&mut self, kind: ContainerKind, start: usize) {
        if let Some(instrument) = &mut self.instrument {
            let function = instrument.fn_stack.last().copied().unwrap_or(0);
            instrument.containers.push(Container { kind, start, function, usings: Vec::new() });
        }
    }

    fn exit_container(&mut self, end: usize) {
        let Some(instrument) = &mut self.instrument else { return };
        let Some(container) = instrument.containers.pop() else { return };
        if container.usings.is_empty() || container.kind != ContainerKind::Block { return; }
        let env = format!("__wRg$u{}", instrument.next_env);
        instrument.next_env += 1;
        instrument.lowering.push(Lowering { pos: container.start, text: format!("const {env} = __wRg$ue(); try {{"), close: false, target: Target::None });
        for (keyword, declarators) in container.usings {
            instrument.replaces.push((keyword, "const"));
            for ((binding, _), init) in declarators {
                if let Some((start, end)) = init {
                    instrument.lowering.push(Lowering { pos: start, text: format!("__wRg$ua({env}, ("), close: false, target: Target::At(binding) });
                    instrument.lowering.push(Lowering { pos: end, text: "))".to_owned(), close: true, target: Target::None });
                }
            }
        }
        instrument.lowering.push(Lowering { pos: end, text: format!("}} catch (__wRg$x) {{ __wRg$uc({env}, __wRg$x) }} finally {{ __wRg$ud({env}) }}"), close: true, target: Target::FunctionEnd(container.function) });
    }

    fn note_using(&mut self, keyword: usize) {
        let Some(instrument) = &mut self.instrument else { return };
        let declarators = std::mem::take(&mut instrument.declarators);
        match instrument.containers.last_mut() {
            Some(container) if container.kind == ContainerKind::Block => container.usings.push((keyword, declarators)),
            Some(_) => {
                instrument.compile_error.get_or_insert_with(|| "'using' declaration is not allowed directly in a switch case or default clause.".to_owned());
            }
            None => {}
        }
    }

    fn note_await_using(&mut self, await_keyword: usize, using_keyword: usize) {
        if let Some(instrument) = &mut self.instrument {
            instrument.await_using = true;
            instrument.replaces.push((await_keyword, "const"));
            instrument.replaces.push((using_keyword, "     "));
        }
    }

    fn node(&self, start: usize, kind: Kind) -> Node { Node { start, end: self.last_tok_end, kind } }

    fn eat(&mut self, ty: Tt) -> PResult<bool> {
        if self.ty == ty {
            self.next(false)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn is_contextual(&self, name: &str) -> bool { self.ty == Tt::Name && self.value == name && !self.contains_esc }

    fn eat_contextual(&mut self, name: &str) -> PResult<bool> {
        if !self.is_contextual(name) { return Ok(false); }
        self.next(false)?;
        Ok(true)
    }

    fn expect_contextual(&mut self, name: &str) -> PResult<()> {
        if !self.eat_contextual(name)? { return self.unexpected(None); }
        Ok(())
    }

    fn can_insert_semicolon(&self) -> bool {
        self.ty == Tt::Eof || self.ty == Tt::BraceR || contains_line_break(&self.input[self.last_tok_end..self.start])
    }

    fn semicolon(&mut self) -> PResult<()> {
        if !self.eat(Tt::Semi)? && !self.can_insert_semicolon() { return self.unexpected(None); }
        Ok(())
    }

    fn after_trailing_comma(&mut self, ty: Tt, not_next: bool) -> PResult<bool> {
        if self.ty == ty {
            if !not_next { self.next(false)?; }
            return Ok(true);
        }
        Ok(false)
    }

    fn expect(&mut self, ty: Tt) -> PResult<()> {
        if !self.eat(ty)? { return self.unexpected(None); }
        Ok(())
    }

    fn check_pattern_errors(&self, errors: Option<&DestructuringErrors>, is_assign: bool) -> PResult<()> {
        let Some(errors) = errors else { return Ok(()) };
        if errors.trailing_comma > -1 {
            return self.raise(errors.trailing_comma as usize, "Comma is not permitted after the rest element");
        }
        let parens = if is_assign { errors.parenthesized_assign } else { errors.parenthesized_bind };
        if parens > -1 {
            return self.raise(parens as usize, if is_assign { "Assigning to rvalue" } else { "Parenthesized pattern" });
        }
        Ok(())
    }

    fn check_expression_errors(&self, errors: Option<&DestructuringErrors>, and_throw: bool) -> PResult<bool> {
        let Some(errors) = errors else { return Ok(false) };
        if !and_throw { return Ok(errors.shorthand_assign >= 0 || errors.double_proto >= 0); }
        if errors.shorthand_assign >= 0 {
            return self.raise(errors.shorthand_assign as usize, "Shorthand property assignments are valid only in destructuring patterns");
        }
        if errors.double_proto >= 0 {
            return self.raise(errors.double_proto as usize, "Redefinition of __proto__ property");
        }
        Ok(false)
    }

    fn check_yield_await_in_default_params(&self) -> PResult<()> {
        if self.yield_pos != 0 && (self.await_pos == 0 || self.yield_pos < self.await_pos) {
            return self.raise(self.yield_pos, "Yield expression cannot be a default value");
        }
        if self.await_pos != 0 { return self.raise(self.await_pos, "Await expression cannot be a default value"); }
        Ok(())
    }

    fn is_simple_assign_target(expr: &Node) -> bool {
        matches!(expr.kind, Kind::Identifier(_) | Kind::MemberExpression { .. })
    }

    fn strict_directive(&self, mut start: usize) -> bool {
        let input = &self.input;
        loop {
            start = skip_white_space(input, start);
            let Some(&quote) = input.get(start) else { return false };
            if quote != 39 && quote != 34 { return false; }
            let mut i = start + 1;
            loop {
                match input.get(i) {
                    None => return false,
                    Some(&92) => {
                        if i + 1 >= input.len() { return false; }
                        i += 2;
                    }
                    Some(&c) if c == quote => break,
                    Some(_) => i += 1,
                }
            }
            let content = &input[start + 1..i];
            let end_literal = i + 1;
            if content.iter().copied().eq("use strict".encode_utf16()) {
                let after = skip_white_space(input, end_literal);
                let next = input.get(after).copied();
                return next == Some(59) || next == Some(125)
                    || (contains_line_break(&input[end_literal..after])
                        && !(next.is_some_and(|c| b"(`.[+-/*%<>=,?^&".iter().any(|&b| b as u16 == c))
                            || next == Some(33) && input.get(after + 1) == Some(&61)));
            }
            start = skip_white_space(input, end_literal);
            if input.get(start) == Some(&59) { start += 1; }
        }
    }

    fn enter_scope(&mut self, flags: u32) {
        self.scope_stack.push(Scope { flags, var: Vec::new(), lexical: Vec::new() });
    }

    fn exit_scope(&mut self) { self.scope_stack.pop(); }

    fn current_scope(&self) -> &Scope { self.scope_stack.last().expect("scope stack is never empty") }

    fn current_var_scope(&self) -> &Scope {
        self.scope_stack.iter().rev()
            .find(|scope| scope.flags & (SCOPE_VAR | SCOPE_CLASS_FIELD_INIT | SCOPE_CLASS_STATIC_BLOCK) != 0)
            .expect("the top scope is a var scope")
    }

    fn current_this_scope(&self) -> &Scope {
        self.scope_stack.iter().rev()
            .find(|scope| scope.flags & (SCOPE_VAR | SCOPE_CLASS_FIELD_INIT | SCOPE_CLASS_STATIC_BLOCK) != 0 && scope.flags & SCOPE_ARROW == 0)
            .expect("the top scope is a this scope")
    }

    fn in_generator(&self) -> bool { self.current_var_scope().flags & SCOPE_GENERATOR != 0 }
    fn in_async(&self) -> bool { self.current_var_scope().flags & SCOPE_ASYNC != 0 }
    fn in_class_static_block(&self) -> bool { self.current_var_scope().flags & SCOPE_CLASS_STATIC_BLOCK != 0 }

    fn can_await(&self) -> bool {
        for scope in self.scope_stack.iter().rev() {
            if scope.flags & (SCOPE_CLASS_STATIC_BLOCK | SCOPE_CLASS_FIELD_INIT) != 0 { return false; }
            if scope.flags & SCOPE_FUNCTION != 0 { return scope.flags & SCOPE_ASYNC != 0; }
        }
        true
    }

    fn allow_super(&self) -> bool { self.current_this_scope().flags & SCOPE_SUPER != 0 }
    fn allow_direct_super(&self) -> bool { self.current_this_scope().flags & SCOPE_DIRECT_SUPER != 0 }

    fn allow_new_dot_target(&self) -> bool {
        self.scope_stack.iter().rev().any(|scope| {
            scope.flags & (SCOPE_CLASS_STATIC_BLOCK | SCOPE_CLASS_FIELD_INIT) != 0
                || scope.flags & SCOPE_FUNCTION != 0 && scope.flags & SCOPE_ARROW == 0
        })
    }

    fn treat_functions_as_var(&self) -> bool { self.current_scope().flags & SCOPE_FUNCTION != 0 }

    fn remove_undefined_export(&mut self, name: &str) {
        if let Some(index) = self.undefined_exports.iter().position(|(n, _)| n == name) {
            self.undefined_exports.remove(index);
        }
    }

    fn declare_name(&mut self, name: &str, binding: Bind, pos: usize) -> PResult<()> {
        let mut redeclared = false;
        match binding {
            Bind::Lexical => {
                let scope = self.scope_stack.last_mut().expect("scope stack is never empty");
                redeclared = scope.lexical.iter().any(|n| n == name) || scope.var.iter().any(|n| n == name);
                scope.lexical.push(name.to_owned());
                if scope.flags & SCOPE_TOP != 0 { self.remove_undefined_export(name); }
            }
            Bind::SimpleCatch => {
                self.scope_stack.last_mut().expect("scope stack is never empty").lexical.push(name.to_owned());
            }
            _ => {
                let mut index = self.scope_stack.len();
                while index > 0 {
                    index -= 1;
                    let scope = &mut self.scope_stack[index];
                    if scope.lexical.iter().any(|n| n == name)
                        && !(scope.flags & SCOPE_SIMPLE_CATCH != 0 && scope.lexical.first().is_some_and(|n| n == name)) {
                        redeclared = true;
                        break;
                    }
                    scope.var.push(name.to_owned());
                    let flags = scope.flags;
                    if flags & SCOPE_TOP != 0 { self.remove_undefined_export(name); }
                    if flags & SCOPE_VAR != 0 { break; }
                }
            }
        }
        if redeclared { return self.raise(pos, format!("Identifier '{name}' has already been declared")); }
        Ok(())
    }

    fn check_local_export(&mut self, id: &Node) {
        let Some(name) = id.name() else { return };
        let top = &self.scope_stack[0];
        if !top.lexical.iter().any(|n| n == name) && !top.var.iter().any(|n| n == name) {
            match self.undefined_exports.iter_mut().find(|(n, _)| n == name) {
                Some(entry) => entry.1 = id.start,
                None => self.undefined_exports.push((name.to_owned(), id.start)),
            }
        }
    }

    fn is_let(&self, context: bool) -> bool {
        if !self.is_contextual("let") { return false; }
        let next = skip_white_space(&self.input, self.pos);
        let ch = self.code(next);
        if ch == Some(91) || ch == Some(92) { return true; }
        if context { return false; }
        if ch == Some(123) || ch.is_some_and(|c| c > 0xd7ff && c < 0xdc00) { return true; }
        if ch.is_some_and(|c| is_identifier_start(c, true)) {
            let mut end = next + 1;
            let mut c = self.code(end);
            while c.is_some_and(|c| is_identifier_char(c, true)) {
                end += 1;
                c = self.code(end);
            }
            if c == Some(92) || c.is_some_and(|c| c > 0xd7ff && c < 0xdc00) { return true; }
            let ident = &self.input[next..end];
            if !(ident.iter().copied().eq("in".encode_utf16()) || ident.iter().copied().eq("instanceof".encode_utf16())) {
                return true;
            }
        }
        false
    }

    fn is_async_function(&self) -> bool {
        if !self.is_contextual("async") { return false; }
        let next = skip_white_space(&self.input, self.pos);
        if contains_line_break(&self.input[self.pos..next]) { return false; }
        if !self.input.get(next..next + 8).is_some_and(|w| w.iter().copied().eq("function".encode_utf16())) { return false; }
        if next + 8 == self.input.len() { return true; }
        let after = self.code(next + 8);
        !(after.is_some_and(|c| is_identifier_char(c, true)) || after.is_some_and(|c| c > 0xd7ff && c < 0xdc00))
    }

    fn is_using_keyword(&self, is_await_using: bool, is_for: bool) -> bool {
        if !self.is_contextual(if is_await_using { "await" } else { "using" }) { return false; }
        let next = skip_white_space(&self.input, self.pos);
        if contains_line_break(&self.input[self.pos..next]) { return false; }
        if is_await_using {
            let using_end = next + 5;
            if !self.input.get(next..using_end).is_some_and(|w| w.iter().copied().eq("using".encode_utf16())) { return false; }
            if using_end == self.input.len() { return false; }
            let after = self.code(using_end);
            if after.is_some_and(|c| is_identifier_char(c, true) || c > 0xd7ff && c < 0xdc00) { return false; }
            let skipped = skip_white_space(&self.input, using_end);
            if contains_line_break(&self.input[using_end..skipped]) { return false; }
        }
        if is_for && self.input.get(next..next + 2).is_some_and(|w| w.iter().copied().eq("of".encode_utf16())) {
            let after = self.code(next + 2);
            if next + 2 == self.input.len() || !after.is_some_and(|c| is_identifier_char(c, true)) && !after.is_some_and(|c| c > 0xd7ff && c < 0xdc00) {
                return false;
            }
        }
        self.code(next).is_some_and(|c| is_identifier_start(c, true) || c == 92)
    }

    fn enter(&mut self, cost: u64) -> PResult<()> {
        self.depth += cost;
        if self.depth > BUDGET + self.allowance { return Err(Fail::Overflow); }
        Ok(())
    }

    /// Parses one nesting level of a construct that charges `cost`.
    fn nest<T>(&mut self, cost: u64, parse: impl FnOnce(&mut Self) -> PResult<T>) -> PResult<T> {
        self.enter(cost)?;
        let result = parse(self);
        self.depth -= cost;
        result
    }

    /// What a regular expression read here may still nest: 2.1.346 checks
    /// its pattern on the stack of the token read that met it.
    pub(super) fn regexp_room(&self) -> u64 {
        BUDGET + self.allowance - self.depth
    }

    fn parse_statement(&mut self, context: bool, top_level: bool, exports: Option<&mut HashSet<String>>) -> PResult<Node> {
        let cost = if matches!(self.ty, Tt::Return | Tt::Throw) { ARGUMENT_STATEMENT } else { STATEMENT };
        self.nest(cost, |parser| parser.parse_statement_inner(context, top_level, exports))
    }

    fn parse_statement_inner(&mut self, context: bool, top_level: bool, exports: Option<&mut HashSet<String>>) -> PResult<Node> {
        let mut starttype = self.ty;
        let start = self.start;
        let mut kind: Option<String> = None;
        if self.is_let(context) {
            starttype = Tt::Var;
            kind = Some("let".to_owned());
        }
        match starttype {
            Tt::Break | Tt::Continue => self.parse_break_continue_statement(start, starttype == Tt::Break),
            Tt::Debugger => {
                self.next(false)?;
                self.semicolon()?;
                Ok(self.node(start, Kind::Other))
            }
            Tt::Do => {
                self.next(false)?;
                self.labels.push(LOOP_LABEL());
                self.parse_statement(true, false, None)?;
                self.labels.pop();
                self.expect(Tt::While)?;
                self.parse_paren_expression()?;
                self.eat(Tt::Semi)?;
                Ok(self.node(start, Kind::Other))
            }
            Tt::For => self.parse_for_statement(start),
            Tt::Function => {
                if context { return self.unexpected(None); }
                self.parse_function_statement(start, false)
            }
            Tt::Class => {
                if context { return self.unexpected(None); }
                self.parse_class(start, ClassKind::Statement)
            }
            Tt::If => {
                self.next(false)?;
                self.parse_paren_expression()?;
                self.parse_statement(true, false, None)?;
                if self.eat(Tt::Else)? { self.parse_statement(true, false, None)?; }
                Ok(self.node(start, Kind::Other))
            }
            Tt::Return => {
                self.next(false)?;
                if !self.eat(Tt::Semi)? && !self.can_insert_semicolon() {
                    let argument = self.parse_expression(ForInit::No, None)?;
                    if let Some(flags) = self.enclosing_function_flags() {
                        if flags & SCOPE_ASYNC != 0 {
                            let open = if flags & SCOPE_GENERATOR != 0 { " await __wRg$((" } else { " __wRg$((" };
                            self.wrap_range(argument.start, argument.end, open);
                        } else if flags & SCOPE_GENERATOR == 0 {
                            self.note_tail(&argument);
                        }
                    }
                    self.semicolon()?;
                }
                Ok(self.node(start, Kind::Other))
            }
            Tt::Switch => self.parse_switch_statement(start),
            Tt::Throw => {
                self.next(false)?;
                if contains_line_break(&self.input[self.last_tok_end..self.start]) {
                    return self.raise(self.last_tok_end, "Illegal newline after throw");
                }
                self.parse_expression(ForInit::No, None)?;
                self.semicolon()?;
                Ok(self.node(start, Kind::Other))
            }
            Tt::Try => self.parse_try_statement(start),
            Tt::Const | Tt::Var => {
                let kind = kind.unwrap_or_else(|| self.value.clone());
                if context && kind != "var" { return self.unexpected(None); }
                self.next(false)?;
                let declarations = self.parse_var(false, &kind)?;
                self.semicolon()?;
                Ok(self.node(start, Kind::VariableDeclaration(declarations)))
            }
            Tt::While => {
                self.next(false)?;
                self.parse_paren_expression()?;
                self.labels.push(LOOP_LABEL());
                self.parse_statement(true, false, None)?;
                self.labels.pop();
                Ok(self.node(start, Kind::Other))
            }
            Tt::With => self.raise(self.start, "'with' in strict mode"),
            Tt::BraceL => self.parse_block(true),
            Tt::Semi => {
                self.next(false)?;
                Ok(self.node(start, Kind::Other))
            }
            Tt::Export | Tt::Import => {
                if starttype == Tt::Import {
                    let next = skip_white_space(&self.input, self.pos);
                    if matches!(self.code(next), Some(40 | 46)) {
                        let expr = self.parse_expression(ForInit::No, None)?;
                        return self.parse_expression_statement(start, expr);
                    }
                }
                if !top_level { return self.raise(self.start, "'import' and 'export' may only appear at the top level"); }
                if starttype == Tt::Import { self.parse_import(start) } else { self.parse_export(start, exports) }
            }
            _ => {
                if self.is_async_function() {
                    if context { return self.unexpected(None); }
                    self.next(false)?;
                    return self.parse_function_statement(start, true);
                }
                let using = if self.is_using_keyword(true, false) { Some("await using") } else if self.is_using_keyword(false, false) { Some("using") } else { None };
                if let Some(using) = using {
                    if using == "await using" {
                        if !self.can_await() { return self.raise(self.start, "Await using cannot appear outside of async function"); }
                        let await_keyword = self.start;
                        self.next(false)?;
                        self.note_await_using(await_keyword, self.start);
                    }
                    let keyword = self.start;
                    self.next(false)?;
                    let declarations = self.parse_var(false, using)?;
                    // A `using` outside a statement list is not lowered; the
                    // engine refuses it.
                    if using == "using" && !context { self.note_using(keyword); }
                    self.semicolon()?;
                    return Ok(self.node(start, Kind::VariableDeclaration(declarations)));
                }
                let maybe_name = self.value.clone();
                let expr = self.parse_expression(ForInit::No, None)?;
                if starttype == Tt::Name && expr.is_identifier() && self.eat(Tt::Colon)? {
                    self.parse_labeled_statement(start, maybe_name, &expr)
                } else {
                    self.parse_expression_statement(start, expr)
                }
            }
        }
    }

    fn parse_break_continue_statement(&mut self, start: usize, is_break: bool) -> PResult<Node> {
        self.next(false)?;
        let mut label: Option<String> = None;
        if self.eat(Tt::Semi)? || self.can_insert_semicolon() {
        } else if self.ty != Tt::Name {
            return self.unexpected(None);
        } else {
            self.label_ident = true;
            let ident = self.parse_ident(false);
            self.label_ident = false;
            label = Some(ident?.name().unwrap_or_default().to_owned());
            self.semicolon()?;
        }
        let found = self.labels.iter().any(|lab| {
            if label.is_none() || lab.name == label {
                if lab.kind.is_some() && (is_break || lab.kind == Some(LabelKind::Loop)) { return true; }
                if label.is_some() && is_break { return true; }
            }
            false
        });
        if !found {
            return self.raise(start, if is_break { "Unsyntactic break" } else { "Unsyntactic continue" });
        }
        Ok(self.node(start, Kind::Other))
    }

    fn parse_for_statement(&mut self, start: usize) -> PResult<Node> {
        self.next(false)?;
        let await_at = if self.can_await() && self.eat_contextual("await")? { Some(self.last_tok_start) } else { None };
        self.labels.push(LOOP_LABEL());
        self.enter_scope(0);
        self.expect(Tt::ParenL)?;
        if self.ty == Tt::Semi {
            if let Some(at) = await_at { return self.unexpected(Some(at)); }
            return self.parse_for(start);
        }
        let is_let = self.is_let(false);
        if self.ty == Tt::Var || self.ty == Tt::Const || is_let {
            let init_start = self.start;
            let kind = if is_let { "let".to_owned() } else { self.value.clone() };
            self.next(false)?;
            let declarations = self.parse_var(true, &kind)?;
            let init = self.node(init_start, Kind::VariableDeclaration(declarations));
            return self.parse_for_after_init(start, init, await_at);
        }
        let starts_with_let = self.is_contextual("let");
        let using = if self.is_using_keyword(false, true) { Some("using") } else if self.is_using_keyword(true, true) { Some("await using") } else { None };
        if let Some(using) = using {
            let init_start = self.start;
            self.next(false)?;
            if using == "await using" {
                self.note_await_using(init_start, self.start);
                self.next(false)?;
            }
            let declarations = self.parse_var(true, using)?;
            if using == "using" {
                if let Some(instrument) = &mut self.instrument {
                    let declarators = std::mem::take(&mut instrument.declarators);
                    instrument.for_using = Some((init_start, declarators));
                }
            }
            let init = self.node(init_start, Kind::VariableDeclaration(declarations));
            return self.parse_for_after_init(start, init, await_at);
        }
        let contains_esc = self.contains_esc;
        let mut errors = DestructuringErrors::new();
        let init_pos = self.start;
        let mut init = if await_at.is_some() {
            self.parse_expr_subscripts(Some(&mut errors), ForInit::Await)?
        } else {
            self.parse_expression(ForInit::Yes, Some(&mut errors))?
        };
        let is_for_of = self.ty != Tt::In && self.is_contextual("of");
        if self.ty == Tt::In || is_for_of {
            if let Some(at) = await_at {
                if self.ty == Tt::In { return self.unexpected(Some(at)); }
            } else if is_for_of && init.start == init_pos && !contains_esc && init.name() == Some("async") {
                return self.unexpected(None);
            }
            if starts_with_let && is_for_of {
                return self.raise(init.start, "The left-hand side of a for-of loop may not start with 'let'.");
            }
            self.to_assignable(&mut init, false, Some(&mut errors))?;
            self.check_lval_pattern(&init, Bind::None, None)?;
            return self.parse_for_in(start, &init, await_at.is_some());
        }
        self.check_expression_errors(Some(&errors), true)?;
        if let Some(at) = await_at { return self.unexpected(Some(at)); }
        self.parse_for(start)
    }

    fn parse_for_after_init(&mut self, start: usize, init: Node, await_at: Option<usize>) -> PResult<Node> {
        let single = matches!(&init.kind, Kind::VariableDeclaration(d) if d.len() == 1);
        if (self.ty == Tt::In || self.is_contextual("of")) && single {
            if self.ty == Tt::In {
                if let Some(at) = await_at { return self.unexpected(Some(at)); }
            }
            return self.parse_for_in(start, &init, await_at.is_some());
        }
        if let Some(at) = await_at { return self.unexpected(Some(at)); }
        self.parse_for(start)
    }

    fn parse_for(&mut self, start: usize) -> PResult<Node> {
        let using = self.instrument.as_mut().and_then(|instrument| instrument.for_using.take());
        self.expect(Tt::Semi)?;
        if self.ty != Tt::Semi { self.parse_expression(ForInit::No, None)?; }
        self.expect(Tt::Semi)?;
        if self.ty != Tt::ParenR { self.parse_expression(ForInit::No, None)?; }
        self.expect(Tt::ParenR)?;
        self.parse_statement(true, false, None)?;
        if let Some((keyword, declarators)) = using {
            let end = self.last_tok_end;
            self.lower_loop(keyword, &declarators, start, String::new(), None, end);
        }
        self.exit_scope();
        self.labels.pop();
        Ok(self.node(start, Kind::Other))
    }

    fn lower_loop(&mut self, keyword: usize, declarators: &[Declarator], open: usize, name: String, binding: Option<usize>, close: usize) {
        let Some(instrument) = &mut self.instrument else { return };
        let function = instrument.fn_stack.last().copied().unwrap_or(0);
        let env = format!("__wRg$u{}", instrument.next_env);
        instrument.next_env += 1;
        instrument.replaces.push((keyword, "const"));
        let add = if name.is_empty() { String::new() } else { format!(" __wRg$ua({env}, {name});") };
        let target = binding.map_or(Target::None, Target::At);
        instrument.lowering.push(Lowering { pos: open, text: format!("{{ const {env} = __wRg$ue(); try {{{add}"), close: false, target });
        for &((binding, _), init) in declarators {
            if let Some((start, end)) = init {
                instrument.lowering.push(Lowering { pos: start, text: format!("__wRg$ua({env}, ("), close: false, target: Target::At(binding) });
                instrument.lowering.push(Lowering { pos: end, text: "))".to_owned(), close: true, target: Target::None });
            }
        }
        instrument.lowering.push(Lowering { pos: close, text: format!("}} catch (__wRg$x) {{ __wRg$uc({env}, __wRg$x) }} finally {{ __wRg$ud({env}) }} }}"), close: true, target: Target::FunctionEnd(function) });
    }

    fn parse_for_in(&mut self, start: usize, init: &Node, is_await: bool) -> PResult<Node> {
        let using = self.instrument.as_mut().and_then(|instrument| instrument.for_using.take());
        let is_for_in = self.ty == Tt::In;
        self.next(false)?;
        if let Kind::VariableDeclaration(declarations) = &init.kind {
            if declarations.first().is_some_and(|(_, has_init)| *has_init) {
                let what = if is_for_in { "for-in" } else { "for-of" };
                return self.raise(init.start, format!("{what} loop variable declaration may not have an initializer"));
            }
        }
        let right = if is_for_in { self.parse_expression(ForInit::No, None)? } else { self.parse_maybe_assign(ForInit::No, None)? };
        self.expect(Tt::ParenR)?;
        let body_start = self.start;
        self.parse_statement(true, false, None)?;
        if let (Some((keyword, declarators)), false) = (using, is_for_in) {
            // Each iteration's binding is a resource of that iteration.
            if let Some(&((binding_start, binding_end), _)) = declarators.first() {
                let name = String::from_utf16_lossy(&self.input[binding_start..binding_end]);
                let end = self.last_tok_end;
                self.lower_loop(keyword, &[], body_start, name, Some(binding_start), end);
            }
        }
        if is_await { self.wrap_range(right.start, right.end, " __wRg$a(("); }
        self.exit_scope();
        self.labels.pop();
        Ok(self.node(start, Kind::Other))
    }

    fn parse_switch_statement(&mut self, start: usize) -> PResult<Node> {
        self.next(false)?;
        self.parse_paren_expression()?;
        self.expect(Tt::BraceL)?;
        self.labels.push(SWITCH_LABEL());
        self.enter_scope(0);
        self.enter_container(ContainerKind::Case, self.last_tok_end);
        let mut cur = false;
        let mut saw_default = false;
        while self.ty != Tt::BraceR {
            if self.ty == Tt::Case || self.ty == Tt::Default {
                let is_case = self.ty == Tt::Case;
                cur = true;
                self.next(false)?;
                if is_case {
                    self.parse_expression(ForInit::No, None)?;
                } else {
                    if saw_default { return self.raise(self.last_tok_start, "Multiple default clauses"); }
                    saw_default = true;
                }
                self.expect(Tt::Colon)?;
            } else {
                if !cur { return self.unexpected(None); }
                self.parse_statement(false, false, None)?;
            }
        }
        self.exit_container(self.start);
        self.exit_scope();
        self.next(false)?;
        self.labels.pop();
        Ok(self.node(start, Kind::Other))
    }

    fn parse_try_statement(&mut self, start: usize) -> PResult<Node> {
        self.next(false)?;
        self.parse_block(true)?;
        let mut handler = false;
        if self.ty == Tt::Catch {
            self.next(false)?;
            if self.eat(Tt::ParenL)? {
                let param = self.parse_binding_atom()?;
                let simple = param.is_identifier();
                self.enter_scope(if simple { SCOPE_SIMPLE_CATCH } else { 0 });
                self.check_lval_pattern(&param, if simple { Bind::SimpleCatch } else { Bind::Lexical }, None)?;
                self.expect(Tt::ParenR)?;
            } else {
                self.enter_scope(0);
            }
            self.parse_block(false)?;
            self.exit_scope();
            handler = true;
        }
        let finalizer = if self.eat(Tt::Finally)? { self.parse_block(true)?; true } else { false };
        if !handler && !finalizer { return self.raise(start, "Missing catch or finally clause"); }
        Ok(self.node(start, Kind::Other))
    }

    fn parse_labeled_statement(&mut self, start: usize, maybe_name: String, expr: &Node) -> PResult<Node> {
        if self.labels.iter().any(|label| label.name.as_deref() == Some(maybe_name.as_str())) {
            return self.raise(expr.start, format!("Label '{maybe_name}' is already declared"));
        }
        let kind = if self.ty.is_loop() { Some(LabelKind::Loop) } else if self.ty == Tt::Switch { Some(LabelKind::Switch) } else { None };
        let statement_start = self.start;
        for label in self.labels.iter_mut().rev() {
            if label.statement_start == Some(start) {
                label.statement_start = Some(statement_start);
                label.kind = kind;
            } else {
                break;
            }
        }
        self.labels.push(Label { name: Some(maybe_name), kind, statement_start: Some(statement_start) });
        self.parse_statement(true, false, None)?;
        self.labels.pop();
        Ok(self.node(start, Kind::Other))
    }

    fn parse_expression_statement(&mut self, start: usize, _expr: Node) -> PResult<Node> {
        self.semicolon()?;
        Ok(self.node(start, Kind::Other))
    }

    fn parse_block(&mut self, create_new_lexical_scope: bool) -> PResult<Node> {
        self.nest(BLOCK, |parser| parser.parse_block_inner(create_new_lexical_scope))
    }

    fn parse_block_inner(&mut self, create_new_lexical_scope: bool) -> PResult<Node> {
        let start = self.start;
        self.expect(Tt::BraceL)?;
        if create_new_lexical_scope { self.enter_scope(0); }
        // The launch wrapper's own body is the script body, after its directive line.
        const WRAPPER_BODY_BRACE: usize = 13;
        let wrapper = self.instrument.is_some() && start == WRAPPER_BODY_BRACE;
        if wrapper { self.allowance = self.depth; }
        self.enter_container(ContainerKind::Block, if wrapper { 28 } else { self.last_tok_end });
        while self.ty != Tt::BraceR {
            self.parse_statement(false, false, None)?;
        }
        self.exit_container(if wrapper { self.start - 1 } else { self.start });
        self.next(false)?;
        if create_new_lexical_scope { self.exit_scope(); }
        Ok(self.node(start, Kind::Other))
    }

    fn parse_var(&mut self, is_for: bool, kind: &str) -> PResult<Vec<(Node, bool)>> {
        let mut declarations = Vec::new();
        let mut declarators = Vec::new();
        loop {
            let id = if kind == "using" || kind == "await using" { self.parse_ident(false)? } else { self.parse_binding_atom()? };
            self.check_lval_pattern(&id, if kind == "var" { Bind::Var } else { Bind::Lexical }, None)?;
            let mut has_init = false;
            let mut init_range = None;
            if self.eat(Tt::Eq)? {
                let init = self.parse_maybe_assign(if is_for { ForInit::Yes } else { ForInit::No }, None)?;
                init_range = Some((init.start, init.end));
                has_init = true;
            } else if kind == "const" && !(self.ty == Tt::In || self.is_contextual("of")) {
                return self.unexpected(None);
            } else if (kind == "using" || kind == "await using") && self.ty != Tt::In && !self.is_contextual("of") {
                return self.raise(self.last_tok_end, format!("Missing initializer in {kind} declaration"));
            } else if !id.is_identifier() && !(is_for && (self.ty == Tt::In || self.is_contextual("of"))) {
                return self.raise(self.last_tok_end, "Complex binding patterns require an initialization value");
            }
            declarators.push(((id.start, id.end), init_range));
            declarations.push((id, has_init));
            if !self.eat(Tt::Comma)? { break; }
        }
        if let Some(instrument) = &mut self.instrument { instrument.declarators = declarators; }
        Ok(declarations)
    }

    fn parse_function_statement(&mut self, start: usize, is_async: bool) -> PResult<Node> {
        self.next(false)?;
        self.parse_function(start, FUNC_STATEMENT, is_async, ForInit::No)
    }

    fn parse_function(&mut self, start: usize, statement: u32, is_async: bool, for_init: ForInit) -> PResult<Node> {
        self.nest(FUNCTION_BODY, |parser| parser.parse_function_inner(start, statement, is_async, for_init))
    }

    fn parse_function_inner(&mut self, start: usize, statement: u32, is_async: bool, for_init: ForInit) -> PResult<Node> {
        if self.ty == Tt::Star && statement & FUNC_HANGING_STATEMENT != 0 { return self.unexpected(None); }
        let generator = self.eat(Tt::Star)?;
        let mut id = None;
        if statement & FUNC_STATEMENT != 0 {
            id = if statement & FUNC_NULLABLE_ID != 0 && self.ty != Tt::Name { None } else { Some(self.parse_ident(false)?) };
            if let Some(id) = &id {
                if statement & FUNC_HANGING_STATEMENT == 0 {
                    let binding = if self.treat_functions_as_var() { Bind::Var } else { Bind::Lexical };
                    self.check_lval_simple(id, binding, None)?;
                }
            }
        }
        let (old_yield, old_await, old_await_ident) = (self.yield_pos, self.await_pos, self.await_ident_pos);
        self.yield_pos = 0;
        self.await_pos = 0;
        self.await_ident_pos = 0;
        self.enter_scope(function_flags(is_async, generator));
        if statement & FUNC_STATEMENT == 0 {
            id = if self.ty == Tt::Name { Some(self.parse_ident(false)?) } else { None };
        }
        self.expect(Tt::ParenL)?;
        let params: Vec<Node> = self.nest(FUNCTION_PARAMS, |parser| parser.parse_binding_list(Tt::ParenR, false, true))?.into_iter().flatten().collect();
        self.check_yield_await_in_default_params()?;
        self.parse_function_body(start, &params, id.as_ref(), false, false, for_init)?;
        self.yield_pos = old_yield;
        self.await_pos = old_await;
        self.await_ident_pos = old_await_ident;
        self.note_function(start);
        Ok(if statement & FUNC_STATEMENT != 0 {
            self.node(start, Kind::Declaration(id.map(Box::new)))
        } else {
            self.node(start, Kind::FunctionExpression(params))
        })
    }

    fn parse_class(&mut self, start: usize, class_kind: ClassKind) -> PResult<Node> {
        self.nest(CLASS, |parser| parser.parse_class_inner(start, class_kind))
    }

    fn parse_class_inner(&mut self, start: usize, class_kind: ClassKind) -> PResult<Node> {
        self.next(false)?;
        let id = if self.ty == Tt::Name {
            let id = self.parse_ident(false)?;
            if class_kind != ClassKind::Expression { self.check_lval_simple(&id, Bind::Lexical, None)?; }
            Some(id)
        } else {
            if class_kind == ClassKind::Statement { return self.unexpected(None); }
            None
        };
        let has_super = if self.eat(Tt::Extends)? {
            self.parse_expr_subscripts(None, ForInit::No)?;
            true
        } else {
            false
        };
        self.private_name_stack.push(PrivateScope { declared: HashMap::new(), used: Vec::new() });
        let mut had_constructor = false;
        self.expect(Tt::BraceL)?;
        while self.ty != Tt::BraceR {
            let Some(element) = self.parse_class_element(has_super)? else { continue };
            if element.kind == ElementKind::Constructor {
                if had_constructor { return self.raise(element.start, "Duplicate constructor in the same class"); }
                had_constructor = true;
            } else if let Some(Node { start: key_start, kind: Kind::PrivateIdentifier(name), .. }) = &element.key {
                if self.is_private_name_conflicted(name, &element) {
                    return self.raise(*key_start, format!("Identifier '#{name}' has already been declared"));
                }
            }
        }
        self.next(false)?;
        self.exit_class_body()?;
        self.note_function(start);
        Ok(if class_kind == ClassKind::Expression {
            self.node(start, Kind::Other)
        } else {
            self.node(start, Kind::Declaration(id.map(Box::new)))
        })
    }

    fn is_private_name_conflicted(&mut self, name: &str, element: &ClassElement) -> bool {
        let next = match (element.kind, element.is_static) {
            (ElementKind::Get, false) => PrivateName::InstanceGet,
            (ElementKind::Set, false) => PrivateName::InstanceSet,
            (ElementKind::Get, true) => PrivateName::StaticGet,
            (ElementKind::Set, true) => PrivateName::StaticSet,
            _ => PrivateName::Plain,
        };
        let declared = &mut self.private_name_stack.last_mut().expect("inside a class body").declared;
        match declared.get(name).copied() {
            Some(curr) if matches!((curr, next),
                (PrivateName::InstanceGet, PrivateName::InstanceSet) | (PrivateName::InstanceSet, PrivateName::InstanceGet)
                | (PrivateName::StaticGet, PrivateName::StaticSet) | (PrivateName::StaticSet, PrivateName::StaticGet)) => {
                declared.insert(name.to_owned(), PrivateName::Plain);
                false
            }
            None => {
                declared.insert(name.to_owned(), next);
                false
            }
            Some(_) => true,
        }
    }

    fn exit_class_body(&mut self) -> PResult<()> {
        let PrivateScope { declared, used } = self.private_name_stack.pop().expect("inside a class body");
        for (name, start) in used {
            if !declared.contains_key(&name) {
                match self.private_name_stack.last_mut() {
                    Some(parent) => parent.used.push((name, start)),
                    None => return self.raise(start, format!("Private field '#{name}' must be declared in an enclosing class")),
                }
            }
        }
        Ok(())
    }

    fn is_class_element_name_start(&self) -> bool {
        matches!(self.ty, Tt::Name | Tt::PrivateId | Tt::Num | Tt::String | Tt::BracketL) || self.ty.keyword().is_some()
    }

    fn check_key_name(element: &ClassElement, name: &str) -> bool {
        !element.computed && element.key.as_ref().is_some_and(|key| match &key.kind {
            Kind::Identifier(n) => n == name,
            Kind::Literal(Some(value)) => value.iter().copied().eq(name.encode_utf16()),
            _ => false,
        })
    }

    fn parse_class_element(&mut self, constructor_allows_super: bool) -> PResult<Option<ClassElement>> {
        if self.eat(Tt::Semi)? { return Ok(None); }
        let start = self.start;
        let mut key_name: Option<String> = None;
        let mut is_generator = false;
        let mut is_async = false;
        let mut kind = ElementKind::Method;
        let mut is_static = false;
        if self.eat_contextual("static")? {
            if self.eat(Tt::BraceL)? {
                self.parse_class_static_block()?;
                return Ok(Some(ClassElement { start, kind: ElementKind::StaticBlock, is_static: false, computed: false, key: None }));
            }
            if self.is_class_element_name_start() || self.ty == Tt::Star { is_static = true; } else { key_name = Some("static".to_owned()); }
        }
        if key_name.is_none() && self.eat_contextual("async")? {
            if (self.is_class_element_name_start() || self.ty == Tt::Star) && !self.can_insert_semicolon() {
                is_async = true;
            } else {
                key_name = Some("async".to_owned());
            }
        }
        if key_name.is_none() && self.eat(Tt::Star)? { is_generator = true; }
        if key_name.is_none() && !is_async && !is_generator {
            let last_value = self.value.clone();
            if self.eat_contextual("get")? || self.eat_contextual("set")? {
                if self.is_class_element_name_start() {
                    kind = if last_value == "get" { ElementKind::Get } else { ElementKind::Set };
                } else {
                    key_name = Some(last_value);
                }
            }
        }
        let mut element = ClassElement { start, kind, is_static, computed: false, key: None };
        if let Some(key_name) = key_name {
            element.key = Some(Node { start: self.last_tok_start, end: self.last_tok_end, kind: Kind::Identifier(key_name) });
        } else if self.ty == Tt::PrivateId {
            if self.value == "constructor" { return self.raise(self.start, "Classes can't have an element named '#constructor'"); }
            element.key = Some(self.parse_private_ident()?);
        } else {
            let (key, computed) = self.parse_property_name()?;
            element.key = Some(key);
            element.computed = computed;
        }
        let key_start = element.key.as_ref().map_or(start, |key| key.start);
        if self.ty == Tt::ParenL || kind != ElementKind::Method || is_generator || is_async {
            let is_constructor = !element.is_static && Self::check_key_name(&element, "constructor");
            let allows_direct_super = is_constructor && constructor_allows_super;
            if is_constructor && kind != ElementKind::Method { return self.raise(key_start, "Constructor can't have get/set modifier"); }
            if is_constructor { element.kind = ElementKind::Constructor; }
            if element.kind == ElementKind::Constructor {
                if is_generator { return self.raise(key_start, "Constructor can't be a generator"); }
                if is_async { return self.raise(key_start, "Constructor can't be an async method"); }
            } else if element.is_static && Self::check_key_name(&element, "prototype") {
                return self.raise(key_start, "Classes may not have a static property named prototype");
            }
            if let Some(key) = &element.key { self.method_name = self.symbol_method_name(key, element.computed); }
            let value = self.parse_method(is_generator, is_async, allows_direct_super)?;
            let Kind::FunctionExpression(params) = &value.kind else { unreachable!("methods are function expressions") };
            if element.kind == ElementKind::Get && !params.is_empty() { return self.raise(value.start, "getter should have no params"); }
            if element.kind == ElementKind::Set && params.len() != 1 { return self.raise(value.start, "setter should have exactly one param"); }
            if element.kind == ElementKind::Set && matches!(params[0].kind, Kind::RestElement(_)) {
                return self.raise(params[0].start, "Setter cannot use rest params");
            }
        } else {
            element.kind = ElementKind::Field;
            if Self::check_key_name(&element, "constructor") {
                return self.raise(key_start, "Classes can't have a field named 'constructor'");
            } else if element.is_static && Self::check_key_name(&element, "prototype") {
                return self.raise(key_start, "Classes can't have a static field named 'prototype'");
            }
            if self.eat(Tt::Eq)? {
                self.enter_scope(SCOPE_CLASS_FIELD_INIT | SCOPE_SUPER);
                self.parse_maybe_assign(ForInit::No, None)?;
                self.exit_scope();
            }
            self.semicolon()?;
        }
        Ok(Some(element))
    }

    fn parse_class_static_block(&mut self) -> PResult<()> {
        let old_labels = std::mem::take(&mut self.labels);
        self.enter_scope(SCOPE_CLASS_STATIC_BLOCK | SCOPE_SUPER);
        self.enter_function();
        self.enter_container(ContainerKind::Block, self.last_tok_end);
        while self.ty != Tt::BraceR {
            self.parse_statement(false, false, None)?;
        }
        self.exit_container(self.start);
        self.next(false)?;
        self.exit_function();
        self.exit_scope();
        self.labels = old_labels;
        Ok(())
    }

    fn parse_export(&mut self, start: usize, mut exports: Option<&mut HashSet<String>>) -> PResult<Node> {
        self.next(false)?;
        if self.eat(Tt::Star)? {
            if self.eat_contextual("as")? {
                let exported = self.parse_module_export_name()?;
                self.check_export(exports.as_deref_mut(), &exported.export_name(), self.last_tok_start)?;
            }
            self.expect_contextual("from")?;
            if self.ty != Tt::String { return self.unexpected(None); }
            self.parse_expr_atom(None, ForInit::No, false)?;
            self.parse_with_clause()?;
            self.semicolon()?;
            return Ok(self.node(start, Kind::Other));
        }
        if self.eat(Tt::Default)? {
            self.check_export(exports, "default", self.last_tok_start)?;
            let is_async = self.ty != Tt::Function && self.is_async_function();
            if self.ty == Tt::Function || is_async {
                let function_start = self.start;
                self.next(false)?;
                if is_async { self.next(false)?; }
                self.parse_function(function_start, FUNC_STATEMENT | FUNC_NULLABLE_ID, is_async, ForInit::No)?;
            } else if self.ty == Tt::Class {
                self.parse_class(self.start, ClassKind::NullableId)?;
            } else {
                self.parse_maybe_assign(ForInit::No, None)?;
                self.semicolon()?;
            }
            return Ok(self.node(start, Kind::Other));
        }
        if self.should_parse_export_statement() {
            let declaration = self.parse_statement(false, false, None)?;
            match &declaration.kind {
                Kind::VariableDeclaration(declarations) => {
                    for (id, _) in declarations {
                        self.check_pattern_export(exports.as_deref_mut(), id)?;
                    }
                }
                Kind::Declaration(Some(id)) => self.check_export(exports, &id.export_name(), id.start)?,
                _ => {}
            }
            return Ok(self.node(start, Kind::Other));
        }
        let specifiers = self.parse_export_specifiers(exports)?;
        if self.eat_contextual("from")? {
            if self.ty != Tt::String { return self.unexpected(None); }
            self.parse_expr_atom(None, ForInit::No, false)?;
            self.parse_with_clause()?;
        } else {
            for local in &specifiers {
                if let Some(name) = local.name() {
                    self.check_unreserved(local.start, name)?;
                }
                self.check_local_export(local);
                if matches!(local.kind, Kind::Literal(_)) {
                    return self.raise(local.start, "A string literal cannot be used as an exported binding without `from`.");
                }
            }
        }
        self.semicolon()?;
        Ok(self.node(start, Kind::Other))
    }

    fn check_export(&self, exports: Option<&mut HashSet<String>>, name: &str, pos: usize) -> PResult<()> {
        let Some(exports) = exports else { return Ok(()) };
        if exports.contains(name) { return self.raise(pos, format!("Duplicate export '{name}'")); }
        exports.insert(name.to_owned());
        Ok(())
    }

    fn check_pattern_export(&self, mut exports: Option<&mut HashSet<String>>, pattern: &Node) -> PResult<()> {
        match &pattern.kind {
            Kind::Identifier(name) => self.check_export(exports, name, pattern.start),
            Kind::ObjectPattern(properties) => {
                for property in properties { self.check_pattern_export(exports.as_deref_mut(), property)?; }
                Ok(())
            }
            Kind::ArrayPattern(elements) => {
                for element in elements.iter().flatten() { self.check_pattern_export(exports.as_deref_mut(), element)?; }
                Ok(())
            }
            Kind::Property(property) => match &property.value {
                Some(value) => self.check_pattern_export(exports, value),
                None => Ok(()),
            },
            Kind::AssignmentPattern(left) => self.check_pattern_export(exports, left),
            Kind::RestElement(argument) => self.check_pattern_export(exports, argument),
            _ => Ok(()),
        }
    }

    fn should_parse_export_statement(&self) -> bool {
        matches!(self.ty, Tt::Var | Tt::Const | Tt::Class | Tt::Function) || self.is_let(false) || self.is_async_function()
    }

    fn parse_export_specifiers(&mut self, mut exports: Option<&mut HashSet<String>>) -> PResult<Vec<Node>> {
        let mut locals = Vec::new();
        let mut first = true;
        self.expect(Tt::BraceL)?;
        while !self.eat(Tt::BraceR)? {
            if !first {
                self.expect(Tt::Comma)?;
                if self.after_trailing_comma(Tt::BraceR, false)? { break; }
            } else {
                first = false;
            }
            let local = self.parse_module_export_name()?;
            let exported = if self.eat_contextual("as")? { self.parse_module_export_name()? } else { local.clone() };
            self.check_export(exports.as_deref_mut(), &exported.export_name(), exported.start)?;
            locals.push(local);
        }
        Ok(locals)
    }

    fn parse_import(&mut self, start: usize) -> PResult<Node> {
        self.next(false)?;
        if self.ty == Tt::String {
            self.parse_expr_atom(None, ForInit::No, false)?;
        } else {
            self.parse_import_specifiers()?;
            self.expect_contextual("from")?;
            if self.ty != Tt::String { return self.unexpected(None); }
            self.parse_expr_atom(None, ForInit::No, false)?;
        }
        self.parse_with_clause()?;
        self.semicolon()?;
        Ok(self.node(start, Kind::Other))
    }

    fn parse_import_specifiers(&mut self) -> PResult<()> {
        if self.ty == Tt::Name {
            let local = self.parse_ident(false)?;
            self.check_lval_simple(&local, Bind::Lexical, None)?;
            if !self.eat(Tt::Comma)? { return Ok(()); }
        }
        if self.ty == Tt::Star {
            self.next(false)?;
            self.expect_contextual("as")?;
            let local = self.parse_ident(false)?;
            return self.check_lval_simple(&local, Bind::Lexical, None);
        }
        self.expect(Tt::BraceL)?;
        let mut first = true;
        while !self.eat(Tt::BraceR)? {
            if !first {
                self.expect(Tt::Comma)?;
                if self.after_trailing_comma(Tt::BraceR, false)? { break; }
            } else {
                first = false;
            }
            let imported = self.parse_module_export_name()?;
            let local = if self.eat_contextual("as")? {
                self.parse_ident(false)?
            } else {
                if let Some(name) = imported.name() { self.check_unreserved(imported.start, name)?; }
                imported
            };
            self.check_lval_simple(&local, Bind::Lexical, None)?;
        }
        Ok(())
    }

    fn parse_with_clause(&mut self) -> PResult<()> {
        if !self.eat(Tt::With)? { return Ok(()); }
        self.expect(Tt::BraceL)?;
        let mut keys = HashSet::new();
        let mut first = true;
        while !self.eat(Tt::BraceR)? {
            if !first {
                self.expect(Tt::Comma)?;
                if self.after_trailing_comma(Tt::BraceR, false)? { break; }
            } else {
                first = false;
            }
            let key = if self.ty == Tt::String { self.parse_expr_atom(None, ForInit::No, false)? } else { self.parse_ident(true)? };
            self.expect(Tt::Colon)?;
            if self.ty != Tt::String { return self.unexpected(None); }
            self.parse_expr_atom(None, ForInit::No, false)?;
            let name = key.export_name();
            if keys.contains(&name) { return self.raise(key.start, format!("Duplicate attribute key '{name}'")); }
            keys.insert(name);
        }
        Ok(())
    }

    fn parse_module_export_name(&mut self) -> PResult<Node> {
        if self.ty == Tt::String {
            let literal = self.parse_literal()?;
            if let Kind::Literal(Some(value)) = &literal.kind {
                if contains_lone_surrogate(value) {
                    return self.raise(literal.start, "An export name cannot include a lone surrogate.");
                }
            }
            return Ok(literal);
        }
        self.parse_ident(true)
    }

    fn to_assignable(&self, node: &mut Node, is_binding: bool, errors: Option<&mut DestructuringErrors>) -> PResult<()> {
        let start = node.start;
        match &mut node.kind {
            Kind::Identifier(name) => {
                if self.in_async() && name == "await" {
                    return self.raise(start, "Cannot use 'await' as identifier inside an async function");
                }
            }
            Kind::ObjectPattern(_) | Kind::ArrayPattern(_) | Kind::AssignmentPattern(_) | Kind::RestElement(_) => {}
            Kind::ObjectExpression(properties) => {
                let mut properties = std::mem::take(properties);
                self.check_pattern_errors(errors.as_deref(), true)?;
                for property in &mut properties {
                    self.to_assignable(property, is_binding, None)?;
                    if let Kind::RestElement(argument) = &property.kind {
                        if matches!(argument.kind, Kind::ArrayPattern(_) | Kind::ObjectPattern(_)) {
                            return self.raise(argument.start, "Unexpected token");
                        }
                    }
                }
                node.kind = Kind::ObjectPattern(properties);
            }
            Kind::Property(property) => {
                if property.kind != PropKind::Init {
                    return self.raise(property.key.start, "Object pattern can't contain getter or setter");
                }
                if let Some(value) = &mut property.value { self.to_assignable(value, is_binding, None)?; }
            }
            Kind::ArrayExpression(elements) => {
                let mut elements = std::mem::take(elements);
                self.check_pattern_errors(errors.as_deref(), true)?;
                self.to_assignable_list(&mut elements, is_binding)?;
                node.kind = Kind::ArrayPattern(elements);
            }
            Kind::SpreadElement(argument) => {
                self.to_assignable(argument, is_binding, None)?;
                if matches!(argument.kind, Kind::AssignmentPattern(_)) {
                    return self.raise(argument.start, "Rest elements cannot have a default value");
                }
                let argument = std::mem::replace(argument, Box::new(Node { start: 0, end: 0, kind: Kind::Other }));
                node.kind = Kind::RestElement(argument);
            }
            Kind::AssignmentExpression { eq, left } => {
                if !*eq { return self.raise(left.end, "Only '=' operator can be used for specifying default value."); }
                self.to_assignable(left, is_binding, None)?;
                let left = std::mem::replace(left, Box::new(Node { start: 0, end: 0, kind: Kind::Other }));
                node.kind = Kind::AssignmentPattern(left);
            }
            Kind::ChainExpression(_) => return self.raise(start, "Optional chaining cannot appear in left-hand side"),
            Kind::MemberExpression { .. } if !is_binding => {}
            _ => return self.raise(start, "Assigning to rvalue"),
        }
        Ok(())
    }

    fn to_assignable_list(&self, elements: &mut [Option<Node>], is_binding: bool) -> PResult<()> {
        for element in elements.iter_mut().flatten() {
            self.to_assignable(element, is_binding, None)?;
        }
        Ok(())
    }

    fn parse_rest_binding(&mut self) -> PResult<Node> {
        let start = self.start;
        self.next(false)?;
        let argument = self.parse_binding_atom()?;
        Ok(self.node(start, Kind::RestElement(Box::new(argument))))
    }

    fn parse_binding_atom(&mut self) -> PResult<Node> {
        match self.ty {
            Tt::BracketL => self.nest(PATTERN, |parser| {
                let start = parser.start;
                parser.next(false)?;
                let elements = parser.parse_binding_list(Tt::BracketR, true, true)?;
                Ok(parser.node(start, Kind::ArrayPattern(elements)))
            }),
            Tt::BraceL => self.nest(PATTERN, |parser| parser.parse_obj(true, None)),
            _ => self.parse_ident(false),
        }
    }

    fn parse_binding_list(&mut self, close: Tt, allow_empty: bool, allow_trailing_comma: bool) -> PResult<Vec<Option<Node>>> {
        let mut elements = Vec::new();
        let mut first = true;
        while !self.eat(close)? {
            if first { first = false; } else { self.expect(Tt::Comma)?; }
            if allow_empty && self.ty == Tt::Comma {
                elements.push(None);
            } else if allow_trailing_comma && self.after_trailing_comma(close, false)? {
                break;
            } else if self.ty == Tt::Ellipsis {
                let rest = self.parse_rest_binding()?;
                elements.push(Some(rest));
                if self.ty == Tt::Comma { return self.raise(self.start, "Comma is not permitted after the rest element"); }
                self.expect(close)?;
                break;
            } else {
                let start = self.start;
                elements.push(Some(self.parse_maybe_default(start, None)?));
            }
        }
        Ok(elements)
    }

    fn parse_maybe_default(&mut self, start: usize, left: Option<Node>) -> PResult<Node> {
        let left = match left { Some(left) => left, None => self.parse_binding_atom()? };
        if !self.eat(Tt::Eq)? { return Ok(left); }
        self.parse_maybe_assign(ForInit::No, None)?;
        Ok(self.node(start, Kind::AssignmentPattern(Box::new(left))))
    }

    fn check_lval_simple(&mut self, expr: &Node, binding: Bind, clashes: Option<&mut HashSet<String>>) -> PResult<()> {
        let is_bind = binding != Bind::None;
        match &expr.kind {
            Kind::Identifier(name) => {
                if is_reserved_strict_bind(name) {
                    let verb = if is_bind { "Binding" } else { "Assigning to" };
                    return self.raise(expr.start, format!("{verb} {name} in strict mode"));
                }
                if is_bind {
                    if binding == Bind::Lexical && name == "let" {
                        return self.raise(expr.start, "let is disallowed as a lexically bound name");
                    }
                    if let Some(clashes) = clashes {
                        if clashes.contains(name) { return self.raise(expr.start, "Argument name clash"); }
                        clashes.insert(name.clone());
                    }
                    if binding != Bind::Outside { self.declare_name(name, binding, expr.start)?; }
                }
                Ok(())
            }
            Kind::ChainExpression(_) => self.raise(expr.start, "Optional chaining cannot appear in left-hand side"),
            Kind::MemberExpression { .. } => {
                if is_bind { return self.raise(expr.start, "Binding member expression"); }
                Ok(())
            }
            _ => self.raise(expr.start, if is_bind { "Binding rvalue" } else { "Assigning to rvalue" }),
        }
    }

    fn check_lval_pattern(&mut self, expr: &Node, binding: Bind, mut clashes: Option<&mut HashSet<String>>) -> PResult<()> {
        match &expr.kind {
            Kind::ObjectPattern(properties) => {
                for property in properties { self.check_lval_inner_pattern(property, binding, clashes.as_deref_mut())?; }
                Ok(())
            }
            Kind::ArrayPattern(elements) => {
                for element in elements.iter().flatten() { self.check_lval_inner_pattern(element, binding, clashes.as_deref_mut())?; }
                Ok(())
            }
            _ => self.check_lval_simple(expr, binding, clashes),
        }
    }

    fn check_lval_inner_pattern(&mut self, expr: &Node, binding: Bind, clashes: Option<&mut HashSet<String>>) -> PResult<()> {
        match &expr.kind {
            Kind::Property(property) => match &property.value {
                Some(value) => self.check_lval_inner_pattern(value, binding, clashes),
                None => Ok(()),
            },
            Kind::AssignmentPattern(left) => self.check_lval_pattern(left, binding, clashes),
            Kind::RestElement(argument) => self.check_lval_pattern(argument, binding, clashes),
            _ => self.check_lval_pattern(expr, binding, clashes),
        }
    }

    fn parse_expression(&mut self, for_init: ForInit, mut errors: Option<&mut DestructuringErrors>) -> PResult<Node> {
        let start = self.start;
        let expr = self.parse_maybe_assign(for_init, errors.as_deref_mut())?;
        if self.ty == Tt::Comma {
            let mut last = (expr.start, expr.end);
            while self.eat(Tt::Comma)? {
                let next = self.parse_maybe_assign(for_init, errors.as_deref_mut())?;
                last = (next.start, next.end);
            }
            let node = self.node(start, Kind::Other);
            self.note_tail_part(&node, vec![last]);
            return Ok(node);
        }
        Ok(expr)
    }

    fn parse_maybe_assign(&mut self, for_init: ForInit, errors: Option<&mut DestructuringErrors>) -> PResult<Node> {
        if self.is_contextual("yield") {
            if self.in_generator() { return self.parse_yield(for_init); }
            self.expr_allowed = false;
        }
        let own = errors.is_none();
        let mut own_errors = DestructuringErrors::new();
        let errors: &mut DestructuringErrors = match errors { Some(errors) => errors, None => &mut own_errors };
        let (mut old_paren_assign, mut old_trailing_comma, mut old_double_proto) = (-1, -1, -1);
        if !own {
            old_paren_assign = errors.parenthesized_assign;
            old_trailing_comma = errors.trailing_comma;
            old_double_proto = errors.double_proto;
            errors.parenthesized_assign = -1;
            errors.trailing_comma = -1;
        }
        let start = self.start;
        if self.ty == Tt::ParenL || self.ty == Tt::Name {
            self.potential_arrow_at = Some(self.start);
            self.potential_arrow_in_for_await = for_init == ForInit::Await;
        }
        let mut left = self.parse_maybe_conditional(for_init, Some(errors))?;
        if self.ty.is_assign() {
            let eq = self.ty == Tt::Eq;
            if eq { self.to_assignable(&mut left, false, Some(errors))?; }
            if !own {
                errors.parenthesized_assign = -1;
                errors.trailing_comma = -1;
                errors.double_proto = -1;
            }
            if errors.shorthand_assign >= left.start as i64 { errors.shorthand_assign = -1; }
            if eq { self.check_lval_pattern(&left, Bind::None, None)?; } else { self.check_lval_simple(&left, Bind::None, None)?; }
            self.next(false)?;
            self.nest(ASSIGN, |parser| parser.parse_maybe_assign(for_init, None))?;
            if old_double_proto > -1 { errors.double_proto = old_double_proto; }
            return Ok(self.node(start, Kind::AssignmentExpression { eq, left: Box::new(left) }));
        } else if own {
            self.check_expression_errors(Some(errors), true)?;
        }
        if old_paren_assign > -1 { errors.parenthesized_assign = old_paren_assign; }
        if old_trailing_comma > -1 { errors.trailing_comma = old_trailing_comma; }
        Ok(left)
    }

    fn parse_maybe_conditional(&mut self, for_init: ForInit, mut errors: Option<&mut DestructuringErrors>) -> PResult<Node> {
        let start = self.start;
        let expr = self.parse_expr_ops(for_init, errors.as_deref_mut())?;
        if self.check_expression_errors(errors.as_deref(), false)? { return Ok(expr); }
        if self.eat(Tt::Question)? {
            let consequent = self.nest(CONDITIONAL, |parser| parser.parse_maybe_assign(ForInit::No, None))?;
            self.expect(Tt::Colon)?;
            let alternate = self.nest(CONDITIONAL, |parser| parser.parse_maybe_assign(for_init, None))?;
            let node = self.node(start, Kind::Other);
            self.note_tail_part(&node, vec![(consequent.start, consequent.end), (alternate.start, alternate.end)]);
            return Ok(node);
        }
        Ok(expr)
    }

    fn parse_expr_ops(&mut self, for_init: ForInit, mut errors: Option<&mut DestructuringErrors>) -> PResult<Node> {
        let start = self.start;
        let expr = self.parse_maybe_unary(errors.as_deref_mut(), false, false, for_init)?;
        if self.check_expression_errors(errors.as_deref(), false)? { return Ok(expr); }
        if expr.start == start && matches!(expr.kind, Kind::ArrowFunctionExpression) { return Ok(expr); }
        self.parse_expr_op(expr, start, -1, for_init)
    }

    fn parse_expr_op(&mut self, left: Node, left_start: usize, min_prec: i32, for_init: ForInit) -> PResult<Node> {
        let Some(prec) = self.ty.binop() else { return Ok(left) };
        if for_init.truthy() && self.ty == Tt::In { return Ok(left); }
        let mut prec = prec as i32;
        if prec <= min_prec { return Ok(left); }
        let logical = matches!(self.ty, Tt::LogicalOr | Tt::LogicalAnd);
        let coalesce = self.ty == Tt::Coalesce;
        if coalesce { prec = 2; }
        self.next(false)?;
        let start = self.start;
        let operand = self.parse_maybe_unary(None, false, false, for_init)?;
        let right = self.parse_expr_op(operand, start, prec, for_init)?;
        let right_range = (right.start, right.end);
        let node = self.build_binary(left_start, right)?;
        if logical || coalesce { self.note_tail_part(&node, vec![right_range]); }
        if logical && self.ty == Tt::Coalesce || coalesce && matches!(self.ty, Tt::LogicalOr | Tt::LogicalAnd) {
            return self.raise(self.start, "Logical expressions and coalesce expressions cannot be mixed. Wrap either by parentheses");
        }
        self.parse_expr_op(node, left_start, min_prec, for_init)
    }

    fn build_binary(&self, start: usize, right: Node) -> PResult<Node> {
        if matches!(right.kind, Kind::PrivateIdentifier(_)) {
            return self.raise(right.start, "Private identifier can only be left side of binary expression");
        }
        Ok(self.node(start, Kind::Other))
    }

    fn parse_maybe_unary(&mut self, mut errors: Option<&mut DestructuringErrors>, mut saw_unary: bool, inc_dec: bool, for_init: ForInit) -> PResult<Node> {
        let start = self.start;
        let expr;
        if self.is_contextual("await") && self.can_await() {
            expr = self.parse_await(for_init)?;
            saw_unary = true;
        } else if self.ty.prefix() {
            let update = self.ty == Tt::IncDec;
            let delete = self.ty == Tt::Delete;
            self.next(false)?;
            let argument = self.nest(PREFIX, |parser| parser.parse_maybe_unary(None, true, update, for_init))?;
            self.check_expression_errors(errors.as_deref(), true)?;
            if update {
                self.check_lval_simple(&argument, Bind::None, None)?;
            } else if delete && matches!(argument.kind, Kind::Identifier(_)) {
                return self.raise(start, "Deleting local variable in strict mode");
            } else if delete && is_private_field_access(&argument) {
                return self.raise(start, "Private fields can not be deleted");
            } else {
                saw_unary = true;
            }
            expr = self.node(start, Kind::Other);
        } else if !saw_unary && self.ty == Tt::PrivateId {
            if for_init.truthy() || self.private_name_stack.is_empty() { return self.unexpected(None); }
            expr = self.parse_private_ident()?;
            if self.ty != Tt::In { return self.unexpected(None); }
        } else {
            let mut subscripts = self.parse_expr_subscripts(errors.as_deref_mut(), for_init)?;
            if self.check_expression_errors(errors.as_deref(), false)? { return Ok(subscripts); }
            while self.ty.postfix() && !self.can_insert_semicolon() {
                self.check_lval_simple(&subscripts, Bind::None, None)?;
                self.next(false)?;
                subscripts = self.node(start, Kind::Other);
            }
            expr = subscripts;
        }
        if !inc_dec && self.eat(Tt::Starstar)? {
            if saw_unary { return self.unexpected(Some(self.last_tok_start)); }
            let right = self.nest(EXPONENT, |parser| parser.parse_maybe_unary(None, false, false, for_init))?;
            return self.build_binary(start, right);
        }
        Ok(expr)
    }

    fn parse_expr_subscripts(&mut self, mut errors: Option<&mut DestructuringErrors>, for_init: ForInit) -> PResult<Node> {
        let start = self.start;
        let expr = self.parse_expr_atom(errors.as_deref_mut(), for_init, false)?;
        if matches!(expr.kind, Kind::ArrowFunctionExpression)
            && !self.input[self.last_tok_start..self.last_tok_end].iter().copied().eq([41u16]) {
            return Ok(expr);
        }
        let result = self.parse_subscripts(expr, start, false, for_init)?;
        if let Some(errors) = errors {
            if matches!(result.kind, Kind::MemberExpression { .. }) {
                let at = result.start as i64;
                if errors.parenthesized_assign >= at { errors.parenthesized_assign = -1; }
                if errors.parenthesized_bind >= at { errors.parenthesized_bind = -1; }
                if errors.trailing_comma >= at { errors.trailing_comma = -1; }
            }
        }
        Ok(result)
    }

    fn parse_subscripts(&mut self, mut base: Node, start: usize, no_calls: bool, for_init: ForInit) -> PResult<Node> {
        let maybe_async_arrow = base.name() == Some("async") && self.last_tok_end == base.end && !self.can_insert_semicolon()
            && base.end - base.start == 5 && self.potential_arrow_at == Some(base.start);
        let mut optional_chained = false;
        loop {
            let element = self.parse_subscript(base, start, no_calls, maybe_async_arrow, optional_chained, for_init)?;
            let (element, same) = match element { Subscript::Same(node) => (node, true), Subscript::New(node) => (node, false) };
            if element.is_optional() { optional_chained = true; }
            if same || matches!(element.kind, Kind::ArrowFunctionExpression) {
                if optional_chained {
                    return Ok(self.node(start, Kind::ChainExpression(Box::new(element))));
                }
                return Ok(element);
            }
            base = element;
        }
    }

    fn parse_subscript(&mut self, base: Node, start: usize, no_calls: bool, maybe_async_arrow: bool, optional_chained: bool, for_init: ForInit) -> PResult<Subscript> {
        let optional = self.eat(Tt::QuestionDot)?;
        if no_calls && optional {
            return self.raise(self.last_tok_start, "Optional chaining cannot appear in the callee of new expressions");
        }
        let computed = self.eat(Tt::BracketL)?;
        if computed || (optional && self.ty != Tt::ParenL && self.ty != Tt::BackQuote) || self.eat(Tt::Dot)? {
            let mut private = false;
            if computed {
                self.nest(MEMBER, |parser| parser.parse_expression(ForInit::No, None))?;
                self.expect(Tt::BracketR)?;
            } else if self.ty == Tt::PrivateId && !matches!(base.kind, Kind::Super) {
                self.parse_private_ident()?;
                private = true;
            } else {
                self.parse_ident(true)?;
            }
            return Ok(Subscript::New(self.node(start, Kind::MemberExpression { optional, private })));
        }
        if !no_calls && self.eat(Tt::ParenL)? {
            let paren = self.last_tok_start;
            let mut errors = DestructuringErrors::new();
            let (old_yield, old_await, old_await_ident) = (self.yield_pos, self.await_pos, self.await_ident_pos);
            self.yield_pos = 0;
            self.await_pos = 0;
            self.await_ident_pos = 0;
            let expr_list = self.nest(CALL, |parser| parser.parse_expr_list(Tt::ParenR, true, false, Some(&mut errors)))?;
            if maybe_async_arrow && !optional && !self.can_insert_semicolon() && self.eat(Tt::Arrow)? {
                self.check_pattern_errors(Some(&errors), false)?;
                self.check_yield_await_in_default_params()?;
                if self.await_ident_pos > 0 {
                    return self.raise(self.await_ident_pos, "Cannot use 'await' as identifier inside an async function");
                }
                self.yield_pos = old_yield;
                self.await_pos = old_await;
                self.await_ident_pos = old_await_ident;
                let params = expr_list.into_iter().flatten().collect();
                return Ok(Subscript::New(self.parse_arrow_expression(start, params, true, for_init)?));
            }
            self.check_expression_errors(Some(&errors), true)?;
            if old_yield != 0 { self.yield_pos = old_yield; }
            if old_await != 0 { self.await_pos = old_await; }
            if old_await_ident != 0 { self.await_ident_pos = old_await_ident; }
            let call = self.node(start, Kind::CallExpression { optional });
            if let Some(instrument) = &mut self.instrument { instrument.calls.insert((call.start, call.end), paren); }
            return Ok(Subscript::New(call));
        }
        if self.ty == Tt::BackQuote {
            if optional || optional_chained {
                return self.raise(self.start, "Optional chaining cannot appear in the tag of tagged template expressions");
            }
            self.parse_template(true)?;
            return Ok(Subscript::New(self.node(start, Kind::Other)));
        }
        Ok(Subscript::Same(base))
    }

    fn parse_expr_atom(&mut self, errors: Option<&mut DestructuringErrors>, for_init: ForInit, for_new: bool) -> PResult<Node> {
        if self.ty == Tt::Slash { self.read_regexp()?; }
        let can_be_arrow = self.potential_arrow_at == Some(self.start);
        let start = self.start;
        match self.ty {
            Tt::Super => {
                if !self.allow_super() { return self.raise(self.start, "'super' keyword outside a method"); }
                self.next(false)?;
                if self.ty == Tt::ParenL && !self.allow_direct_super() {
                    return self.raise(start, "super() call outside constructor of a subclass");
                }
                if !matches!(self.ty, Tt::Dot | Tt::BracketL | Tt::ParenL) { return self.unexpected(None); }
                Ok(self.node(start, Kind::Super))
            }
            Tt::This | Tt::Regexp | Tt::Null | Tt::True | Tt::False => {
                let literal = self.ty != Tt::This;
                self.next(false)?;
                Ok(self.node(start, if literal { Kind::Literal(None) } else { Kind::Other }))
            }
            Tt::Name => {
                let contains_esc = self.contains_esc;
                let id = self.parse_ident(false)?;
                if !contains_esc && id.name() == Some("async") && !self.can_insert_semicolon() && self.eat(Tt::Function)? {
                    self.override_context(Ctx::FExpr);
                    return self.parse_function(start, 0, true, for_init);
                }
                if can_be_arrow && !self.can_insert_semicolon() {
                    if self.eat(Tt::Arrow)? {
                        return self.parse_arrow_expression(start, vec![id], false, for_init);
                    }
                    if id.name() == Some("async") && self.ty == Tt::Name && !contains_esc
                        && (!self.potential_arrow_in_for_await || self.value != "of" || self.contains_esc) {
                        let id = self.parse_ident(false)?;
                        if self.can_insert_semicolon() || !self.eat(Tt::Arrow)? { return self.unexpected(None); }
                        return self.parse_arrow_expression(start, vec![id], true, for_init);
                    }
                }
                Ok(id)
            }
            Tt::Num | Tt::String => self.parse_literal(),
            Tt::ParenL => {
                let expr = self.parse_paren_and_distinguish_expression(can_be_arrow, for_init)?;
                if let Some(errors) = errors {
                    if errors.parenthesized_assign < 0 && !Self::is_simple_assign_target(&expr) {
                        errors.parenthesized_assign = start as i64;
                    }
                    if errors.parenthesized_bind < 0 { errors.parenthesized_bind = start as i64; }
                }
                Ok(expr)
            }
            Tt::BracketL => {
                self.next(false)?;
                let elements = self.parse_expr_list(Tt::BracketR, true, true, errors)?;
                Ok(self.node(start, Kind::ArrayExpression(elements)))
            }
            Tt::BraceL => {
                self.override_context(Ctx::BExpr);
                self.parse_obj(false, errors)
            }
            Tt::Function => {
                self.next(false)?;
                self.parse_function(start, 0, false, ForInit::No)
            }
            Tt::Class => self.parse_class(start, ClassKind::Expression),
            Tt::New => self.parse_new(),
            Tt::BackQuote => self.parse_template(false),
            Tt::Import => self.parse_expr_import(for_new),
            _ => self.unexpected(None),
        }
    }

    fn parse_expr_import(&mut self, for_new: bool) -> PResult<Node> {
        let start = self.start;
        if self.contains_esc { return self.raise(self.start, "Escape sequence in keyword import"); }
        self.next(false)?;
        if self.ty == Tt::ParenL && !for_new {
            self.next(false)?;
            self.nest(IMPORT, |parser| parser.parse_maybe_assign(ForInit::No, None))?;
            if !self.eat(Tt::ParenR)? {
                self.expect(Tt::Comma)?;
                if !self.after_trailing_comma(Tt::ParenR, false)? {
                    self.nest(IMPORT, |parser| parser.parse_maybe_assign(ForInit::No, None))?;
                    if !self.eat(Tt::ParenR)? {
                        self.expect(Tt::Comma)?;
                        if !self.after_trailing_comma(Tt::ParenR, false)? { return self.unexpected(None); }
                    }
                }
            }
            self.refuse(|| "import() is not available in workflow scripts.".to_owned());
            return Ok(self.node(start, Kind::Other));
        }
        if self.ty == Tt::Dot {
            self.next(false)?;
            let contains_esc = self.contains_esc;
            let property = self.parse_ident(true)?;
            if property.name() != Some("meta") {
                return self.raise(property.start, "The only valid meta property for import is 'import.meta'");
            }
            if contains_esc { return self.raise(start, "'import.meta' must not contain escaped characters"); }
            if self.instrument.is_some() { return self.raise(start, "Cannot use 'import.meta' outside a module"); }
            return Ok(self.node(start, Kind::Other));
        }
        self.unexpected(None)
    }

    fn parse_literal(&mut self) -> PResult<Node> {
        let start = self.start;
        let value = if self.ty == Tt::String { Some(std::mem::take(&mut self.str_value)) } else { None };
        self.next(false)?;
        Ok(self.node(start, Kind::Literal(value)))
    }

    fn parse_paren_expression(&mut self) -> PResult<()> {
        self.expect(Tt::ParenL)?;
        self.parse_expression(ForInit::No, None)?;
        self.expect(Tt::ParenR)
    }

    fn parse_paren_and_distinguish_expression(&mut self, can_be_arrow: bool, for_init: ForInit) -> PResult<Node> {
        self.nest(PAREN, |parser| parser.parse_paren_inner(can_be_arrow, for_init))
    }

    fn parse_paren_inner(&mut self, can_be_arrow: bool, for_init: ForInit) -> PResult<Node> {
        let start = self.start;
        self.next(false)?;
        let inner_start = self.start;
        let mut expr_list = Vec::new();
        let mut first = true;
        let mut last_is_comma = false;
        let mut errors = DestructuringErrors::new();
        let (old_yield, old_await) = (self.yield_pos, self.await_pos);
        let mut spread_start = None;
        self.yield_pos = 0;
        self.await_pos = 0;
        while self.ty != Tt::ParenR {
            if first { first = false; } else { self.expect(Tt::Comma)?; }
            if self.after_trailing_comma(Tt::ParenR, true)? {
                last_is_comma = true;
                break;
            } else if self.ty == Tt::Ellipsis {
                spread_start = Some(self.start);
                expr_list.push(self.parse_rest_binding()?);
                if self.ty == Tt::Comma { return self.raise(self.start, "Comma is not permitted after the rest element"); }
                break;
            } else {
                expr_list.push(self.parse_maybe_assign(ForInit::No, Some(&mut errors))?);
            }
        }
        let inner_end = self.last_tok_end;
        self.expect(Tt::ParenR)?;
        if can_be_arrow && !self.can_insert_semicolon() && self.eat(Tt::Arrow)? {
            self.check_pattern_errors(Some(&errors), false)?;
            self.check_yield_await_in_default_params()?;
            self.yield_pos = old_yield;
            self.await_pos = old_await;
            // The parentheses were the arrow's parameter list, not a level of their own.
            self.depth -= PAREN - ARROW_PARAMS;
            let arrow = self.parse_arrow_expression(start, expr_list, false, for_init);
            self.depth += PAREN - ARROW_PARAMS;
            return arrow;
        }
        if expr_list.is_empty() || last_is_comma { return self.unexpected(Some(self.last_tok_start)); }
        if let Some(at) = spread_start { return self.unexpected(Some(at)); }
        self.check_expression_errors(Some(&errors), true)?;
        if old_yield != 0 { self.yield_pos = old_yield; }
        if old_await != 0 { self.await_pos = old_await; }
        if expr_list.len() > 1 {
            let last = expr_list.last().map(|node| (node.start, node.end)).expect("two expressions");
            let node = Node { start: inner_start, end: inner_end, kind: Kind::Other };
            self.note_tail_part(&node, vec![last]);
            return Ok(node);
        }
        Ok(expr_list.pop().expect("one expression"))
    }

    fn parse_new(&mut self) -> PResult<Node> {
        if self.contains_esc { return self.raise(self.start, "Escape sequence in keyword new"); }
        let start = self.start;
        self.next(false)?;
        if self.ty == Tt::Dot {
            self.next(false)?;
            let contains_esc = self.contains_esc;
            let property = self.parse_ident(true)?;
            if property.name() != Some("target") {
                return self.raise(property.start, "The only valid meta property for new is 'new.target'");
            }
            if contains_esc { return self.raise(start, "'new.target' must not contain escaped characters"); }
            if !self.allow_new_dot_target() {
                return self.raise(start, "'new.target' can only be used in functions and class static block");
            }
            return Ok(self.node(start, Kind::Other));
        }
        let callee_start = self.start;
        self.nest(NEW, |parser| {
            let atom = parser.parse_expr_atom(None, ForInit::No, true)?;
            parser.parse_subscripts(atom, callee_start, true, ForInit::No)?;
            if parser.eat(Tt::ParenL)? { parser.parse_expr_list(Tt::ParenR, true, false, None)?; }
            Ok(())
        })?;
        Ok(self.node(start, Kind::Other))
    }

    fn parse_template_element(&mut self, is_tagged: bool) -> PResult<bool> {
        if self.ty == Tt::InvalidTemplate && !is_tagged {
            return self.raise(self.start, "Bad escape sequence in untagged template literal");
        }
        self.next(false)?;
        Ok(self.ty == Tt::BackQuote)
    }

    fn parse_template(&mut self, is_tagged: bool) -> PResult<Node> {
        let start = self.start;
        self.next(false)?;
        let mut tail = self.parse_template_element(is_tagged)?;
        while !tail {
            if self.ty == Tt::Eof { return self.raise(self.pos, "Unterminated template literal"); }
            self.expect(Tt::DollarBraceL)?;
            self.nest(TEMPLATE, |parser| parser.parse_expression(ForInit::No, None))?;
            self.expect(Tt::BraceR)?;
            tail = self.parse_template_element(is_tagged)?;
        }
        self.next(false)?;
        Ok(self.node(start, Kind::Other))
    }

    fn is_async_prop(&self, key: &Node, computed: bool) -> bool {
        !computed && key.name() == Some("async")
            && (matches!(self.ty, Tt::Name | Tt::Num | Tt::String | Tt::BracketL | Tt::Star) || self.ty.keyword().is_some())
            && !contains_line_break(&self.input[self.last_tok_end..self.start])
    }

    fn parse_obj(&mut self, is_pattern: bool, errors: Option<&mut DestructuringErrors>) -> PResult<Node> {
        // A pattern's level is charged by its binding.
        self.nest(if is_pattern { 0 } else { OBJECT }, |parser| parser.parse_obj_inner(is_pattern, errors))
    }

    fn parse_obj_inner(&mut self, is_pattern: bool, mut errors: Option<&mut DestructuringErrors>) -> PResult<Node> {
        let start = self.start;
        let mut first = true;
        let mut saw_proto = false;
        let mut properties = Vec::new();
        self.next(false)?;
        while !self.eat(Tt::BraceR)? {
            if !first {
                self.expect(Tt::Comma)?;
                if self.after_trailing_comma(Tt::BraceR, false)? { break; }
            } else {
                first = false;
            }
            let property = self.parse_property(is_pattern, errors.as_deref_mut())?;
            if !is_pattern { self.check_prop_clash(&property, &mut saw_proto, errors.as_deref_mut())?; }
            properties.push(property);
        }
        Ok(self.node(start, if is_pattern { Kind::ObjectPattern(properties) } else { Kind::ObjectExpression(properties) }))
    }

    fn check_prop_clash(&self, property: &Node, saw_proto: &mut bool, errors: Option<&mut DestructuringErrors>) -> PResult<()> {
        let Kind::Property(prop) = &property.kind else { return Ok(()) };
        if prop.computed || prop.method || prop.shorthand { return Ok(()); }
        let is_proto = match &prop.key.kind {
            Kind::Identifier(name) => name == "__proto__",
            Kind::Literal(Some(value)) => value.iter().copied().eq("__proto__".encode_utf16()),
            Kind::Literal(None) => false,
            _ => return Ok(()),
        };
        if is_proto && prop.kind == PropKind::Init {
            if *saw_proto {
                match errors {
                    Some(errors) => {
                        if errors.double_proto < 0 { errors.double_proto = prop.key.start as i64; }
                    }
                    None => return self.raise(prop.key.start, "Redefinition of __proto__ property"),
                }
            }
            *saw_proto = true;
        }
        Ok(())
    }

    fn parse_property(&mut self, is_pattern: bool, errors: Option<&mut DestructuringErrors>) -> PResult<Node> {
        let start = self.start;
        if self.eat(Tt::Ellipsis)? {
            if is_pattern {
                let argument = self.parse_ident(false)?;
                if self.ty == Tt::Comma { return self.raise(self.start, "Comma is not permitted after the rest element"); }
                return Ok(self.node(start, Kind::RestElement(Box::new(argument))));
            }
            let mut errors = errors;
            let argument = self.parse_maybe_assign(ForInit::No, errors.as_deref_mut())?;
            if self.ty == Tt::Comma {
                if let Some(errors) = errors {
                    if errors.trailing_comma < 0 { errors.trailing_comma = self.start as i64; }
                }
            }
            return Ok(self.node(start, Kind::SpreadElement(Box::new(argument))));
        }
        let start_pos = if is_pattern || errors.is_some() { Some(self.start) } else { None };
        let mut is_generator = if !is_pattern { self.eat(Tt::Star)? } else { false };
        let contains_esc = self.contains_esc;
        let (mut key, mut computed) = self.parse_property_name()?;
        let is_async = if !is_pattern && !contains_esc && !is_generator && self.is_async_prop(&key, computed) {
            is_generator = self.eat(Tt::Star)?;
            (key, computed) = self.parse_property_name()?;
            true
        } else {
            false
        };
        let prop = self.parse_property_value(key, computed, is_pattern, is_generator, is_async, start_pos, errors, contains_esc)?;
        Ok(self.node(start, Kind::Property(Box::new(prop))))
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_property_value(&mut self, key: Node, computed: bool, is_pattern: bool, is_generator: bool, is_async: bool,
        start_pos: Option<usize>, errors: Option<&mut DestructuringErrors>, contains_esc: bool) -> PResult<Prop> {
        let mut prop = Prop { key, value: None, kind: PropKind::Init, method: false, shorthand: false, computed };
        if (is_generator || is_async) && self.ty == Tt::Colon { return self.unexpected(None); }
        if self.eat(Tt::Colon)? {
            prop.value = Some(if is_pattern {
                let start = self.start;
                self.parse_maybe_default(start, None)?
            } else {
                self.parse_maybe_assign(ForInit::No, errors)?
            });
        } else if self.ty == Tt::ParenL {
            if is_pattern { return self.unexpected(None); }
            prop.method = true;
            self.method_name = self.symbol_method_name(&prop.key, prop.computed);
            prop.value = Some(self.parse_method(is_generator, is_async, false)?);
        } else if !is_pattern && !contains_esc && !computed && matches!(prop.key.name(), Some("get" | "set"))
            && !matches!(self.ty, Tt::Comma | Tt::BraceR | Tt::Eq) {
            if is_generator || is_async { return self.unexpected(None); }
            prop.kind = if prop.key.name() == Some("get") { PropKind::Get } else { PropKind::Set };
            let (key, computed) = self.parse_property_name()?;
            prop.key = key;
            prop.computed = computed;
            let value = self.parse_method(false, false, false)?;
            let Kind::FunctionExpression(params) = &value.kind else { unreachable!("methods are function expressions") };
            let expected = if prop.kind == PropKind::Get { 0 } else { 1 };
            if params.len() != expected {
                return self.raise(value.start, if prop.kind == PropKind::Get { "getter should have no params" } else { "setter should have exactly one param" });
            } else if prop.kind == PropKind::Set && matches!(params[0].kind, Kind::RestElement(_)) {
                return self.raise(params[0].start, "Setter cannot use rest params");
            }
            prop.value = Some(value);
        } else if !computed && prop.key.is_identifier() {
            if is_generator || is_async { return self.unexpected(None); }
            let name = prop.key.name().unwrap_or_default().to_owned();
            self.check_unreserved(prop.key.start, &name)?;
            if name == "await" && self.await_ident_pos == 0 { self.await_ident_pos = start_pos.unwrap_or(0); }
            self.check_reserved_name(&name);
            let key = prop.key.clone();
            prop.value = Some(if is_pattern {
                self.parse_maybe_default(start_pos.unwrap_or(0), Some(key))?
            } else if self.ty == Tt::Eq && errors.is_some() {
                let errors = errors.expect("checked");
                if errors.shorthand_assign < 0 { errors.shorthand_assign = self.start as i64; }
                self.parse_maybe_default(start_pos.unwrap_or(0), Some(key))?
            } else {
                key
            });
            prop.shorthand = true;
        } else {
            return self.unexpected(None);
        }
        Ok(prop)
    }

    fn parse_property_name(&mut self) -> PResult<(Node, bool)> {
        if self.eat(Tt::BracketL)? {
            let key = self.parse_maybe_assign(ForInit::No, None)?;
            self.expect(Tt::BracketR)?;
            return Ok((key, true));
        }
        let key = if matches!(self.ty, Tt::Num | Tt::String) { self.parse_expr_atom(None, ForInit::No, false)? } else { self.parse_ident(true)? };
        Ok((key, false))
    }

    fn parse_method(&mut self, is_generator: bool, is_async: bool, allow_direct_super: bool) -> PResult<Node> {
        let name = self.method_name.take();
        let start = self.start;
        let (old_yield, old_await, old_await_ident) = (self.yield_pos, self.await_pos, self.await_ident_pos);
        self.yield_pos = 0;
        self.await_pos = 0;
        self.await_ident_pos = 0;
        self.enter_scope(function_flags(is_async, is_generator) | SCOPE_SUPER | if allow_direct_super { SCOPE_DIRECT_SUPER } else { 0 });
        self.expect(Tt::ParenL)?;
        let params: Vec<Node> = self.parse_binding_list(Tt::ParenR, false, true)?.into_iter().flatten().collect();
        self.check_yield_await_in_default_params()?;
        self.parse_function_body(start, &params, None, false, true, ForInit::No)?;
        self.yield_pos = old_yield;
        self.await_pos = old_await;
        self.await_ident_pos = old_await_ident;
        self.note_function(start);
        if let (Some(name), Some(instrument)) = (name, &mut self.instrument) {
            if let Some(last) = instrument.functions.last_mut() { last.2 = Some(name); }
        }
        Ok(self.node(start, Kind::FunctionExpression(params)))
    }

    fn parse_arrow_expression(&mut self, start: usize, params: Vec<Node>, is_async: bool, for_init: ForInit) -> PResult<Node> {
        self.nest(ARROW, |parser| parser.parse_arrow_expression_inner(start, params, is_async, for_init))
    }

    fn parse_arrow_expression_inner(&mut self, start: usize, mut params: Vec<Node>, is_async: bool, for_init: ForInit) -> PResult<Node> {
        let (old_yield, old_await, old_await_ident) = (self.yield_pos, self.await_pos, self.await_ident_pos);
        self.enter_scope(function_flags(is_async, false) | SCOPE_ARROW);
        self.yield_pos = 0;
        self.await_pos = 0;
        self.await_ident_pos = 0;
        for param in &mut params { self.to_assignable(param, true, None)?; }
        self.parse_function_body(start, &params, None, true, false, for_init)?;
        self.yield_pos = old_yield;
        self.await_pos = old_await;
        self.await_ident_pos = old_await_ident;
        self.note_function(start);
        Ok(self.node(start, Kind::ArrowFunctionExpression))
    }

    fn parse_function_body(&mut self, start: usize, params: &[Node], id: Option<&Node>, is_arrow: bool, _is_method: bool, for_init: ForInit) -> PResult<()> {
        if is_arrow && self.ty != Tt::BraceL {
            let body = self.parse_maybe_assign(for_init, None)?;
            if self.current_scope().flags & SCOPE_ASYNC != 0 { self.wrap_range(body.start, body.end, " __wRg$(("); } else { self.note_tail(&body); }
            self.check_params(params)?;
        } else {
            let non_simple = !params.iter().all(Node::is_identifier);
            if non_simple && self.strict_directive(self.end) {
                return self.raise(start, "Illegal 'use strict' directive in function with non-simple parameter list");
            }
            let old_labels = std::mem::take(&mut self.labels);
            self.check_params(params)?;
            if let Some(id) = id { self.check_lval_simple(id, Bind::Outside, None)?; }
            self.enter_function();
            self.parse_block(false)?;
            self.exit_function();
            self.labels = old_labels;
        }
        self.exit_scope();
        Ok(())
    }

    fn check_params(&mut self, params: &[Node]) -> PResult<()> {
        let mut names = HashSet::new();
        for param in params {
            self.check_lval_inner_pattern(param, Bind::Var, Some(&mut names))?;
        }
        Ok(())
    }

    fn parse_expr_list(&mut self, close: Tt, allow_trailing_comma: bool, allow_empty: bool, errors: Option<&mut DestructuringErrors>) -> PResult<Vec<Option<Node>>> {
        self.nest(LIST, |parser| parser.parse_expr_list_inner(close, allow_trailing_comma, allow_empty, errors))
    }

    fn parse_expr_list_inner(&mut self, close: Tt, allow_trailing_comma: bool, allow_empty: bool, mut errors: Option<&mut DestructuringErrors>) -> PResult<Vec<Option<Node>>> {
        let mut elements = Vec::new();
        let mut first = true;
        while !self.eat(close)? {
            if !first {
                self.expect(Tt::Comma)?;
                if allow_trailing_comma && self.after_trailing_comma(close, false)? { break; }
            } else {
                first = false;
            }
            if allow_empty && self.ty == Tt::Comma {
                elements.push(None);
            } else if self.ty == Tt::Ellipsis {
                let start = self.start;
                self.next(false)?;
                let argument = self.parse_maybe_assign(ForInit::No, errors.as_deref_mut())?;
                elements.push(Some(self.node(start, Kind::SpreadElement(Box::new(argument)))));
                if self.ty == Tt::Comma {
                    if let Some(errors) = errors.as_deref_mut() {
                        if errors.trailing_comma < 0 { errors.trailing_comma = self.start as i64; }
                    }
                }
            } else {
                elements.push(Some(self.parse_maybe_assign(ForInit::No, errors.as_deref_mut())?));
            }
        }
        Ok(elements)
    }

    fn check_unreserved(&self, start: usize, name: &str) -> PResult<()> {
        if self.in_generator() && name == "yield" {
            return self.raise(start, "Cannot use 'yield' as identifier inside a generator");
        }
        if self.in_async() && name == "await" {
            return self.raise(start, "Cannot use 'await' as identifier inside an async function");
        }
        if self.current_this_scope().flags & SCOPE_VAR == 0 && name == "arguments" {
            return self.raise(start, "Cannot use 'arguments' in class field initializer");
        }
        if self.in_class_static_block() && (name == "arguments" || name == "await") {
            return self.raise(start, format!("Cannot use {name} in class static initialization block"));
        }
        if is_keyword(name) { return self.raise(start, format!("Unexpected keyword '{name}'")); }
        if is_reserved_strict(name) {
            if !self.in_async() && name == "await" {
                return self.raise(start, "Cannot use keyword 'await' outside an async function");
            }
            return self.raise(start, format!("The keyword '{name}' is reserved"));
        }
        Ok(())
    }

    fn parse_ident(&mut self, liberal: bool) -> PResult<Node> {
        let start = self.start;
        let name = if self.ty == Tt::Name {
            self.value.clone()
        } else if let Some(keyword) = self.ty.keyword() {
            // `class` and `function` push a context that a property name never pops.
            if (keyword == "class" || keyword == "function")
                && (self.last_tok_end != self.last_tok_start + 1 || self.code(self.last_tok_start) != Some(46)) {
                self.context.pop();
            }
            self.ty = Tt::Name;
            keyword.to_owned()
        } else {
            return self.unexpected(None);
        };
        self.next(liberal)?;
        let node = self.node(start, Kind::Identifier(name));
        if !liberal {
            let name = node.name().unwrap_or_default().to_owned();
            self.check_unreserved(start, &name)?;
            if name == "await" && self.await_ident_pos == 0 { self.await_ident_pos = start; }
            if !self.label_ident { self.check_reserved_name(&name); }
        }
        Ok(node)
    }

    fn parse_private_ident(&mut self) -> PResult<Node> {
        let start = self.start;
        if self.ty != Tt::PrivateId { return self.unexpected(None); }
        let name = self.value.clone();
        self.next(false)?;
        match self.private_name_stack.last_mut() {
            None => return self.raise(start, format!("Private field '#{name}' must be declared in an enclosing class")),
            Some(scope) => scope.used.push((name.clone(), start)),
        }
        Ok(self.node(start, Kind::PrivateIdentifier(name)))
    }

    fn parse_yield(&mut self, for_init: ForInit) -> PResult<Node> {
        if self.yield_pos == 0 { self.yield_pos = self.start; }
        let start = self.start;
        self.next(false)?;
        if !(self.ty == Tt::Semi || self.can_insert_semicolon() || self.ty != Tt::Star && !self.ty.starts_expr()) {
            let delegate = self.eat(Tt::Star)?;
            let argument = self.parse_maybe_assign(for_init, None)?;
            let flags = self.enclosing_function_flags().unwrap_or(0);
            if flags & SCOPE_ASYNC != 0 && flags & SCOPE_GENERATOR != 0 {
                self.wrap_range(argument.start, argument.end, if delegate { " __wRg$a((" } else { " __wRg$((" });
            }
        }
        Ok(self.node(start, Kind::Other))
    }

    fn parse_await(&mut self, for_init: ForInit) -> PResult<Node> {
        if self.await_pos == 0 { self.await_pos = self.start; }
        let start = self.start;
        self.next(false)?;
        let argument = self.nest(AWAIT, |parser| parser.parse_maybe_unary(None, true, false, for_init))?;
        self.wrap_range(argument.start, argument.end, " __wRg$((");
        Ok(self.node(start, Kind::Other))
    }
}

fn is_private_field_access(node: &Node) -> bool {
    match &node.kind {
        Kind::MemberExpression { private, .. } => *private,
        Kind::ChainExpression(expression) => is_private_field_access(expression),
        _ => false,
    }
}
