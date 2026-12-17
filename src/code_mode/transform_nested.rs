use std::collections::HashSet;
use std::ops::Range;

use oxc_ast::ast::*;
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use oxc_syntax::scope::ScopeFlags;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Edit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TextPos {
    pub edit: usize,
    pub offset: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BlockFunction {
    pub original: Range<usize>,
    pub emitted: Option<(TextPos, TextPos)>,
}

#[derive(Debug, Default)]
pub(super) struct NestedOut {
    pub edits: Vec<Edit>,
    pub globals: Vec<String>,
    pub bare: Vec<String>,
    pub block_functions: Vec<BlockFunction>,
    pub top_level_for_await: bool,
}

pub(super) fn collect_nested<'a>(src: &str, stmt: &Statement<'a>, out: &mut NestedOut) {
    let span = stmt.span();
    let mut walker = Walker {
        src,
        ops: Vec::new(),
        globals: Vec::new(),
        assigned: HashSet::new(),
        block_functions: Vec::new(),
        depth: 0,
        for_await: false,
        root: Root { start: span.start as usize, end: span.end as usize, in_list: true },
    };
    walker.visit_statement(stmt);
    walker.finish(out);
}

enum Part {
    Text(String),
    Src(usize, usize),
    Mark(usize, bool),
}

struct Mark {
    id: usize,
    start: bool,
    offset: usize,
}

enum OpKind {
    Replace(String, Option<(usize, usize)>),
    Insert(Vec<Part>),
}

struct Op {
    lo: usize,
    hi: usize,
    kind: OpKind,
}

#[derive(Clone, Copy)]
struct Root {
    start: usize,
    end: usize,
    in_list: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum ListKind {
    Block,
    Case,
    Body,
}

#[derive(Clone, Copy, PartialEq)]
enum Single {
    Cond,
    Hoist,
}

#[derive(Clone, Copy)]
enum Site {
    List { need_semi: bool, removal: &'static str },
    Single,
    ForInit,
}

struct Walker<'s> {
    src: &'s str,
    ops: Vec<Op>,
    globals: Vec<String>,
    assigned: HashSet<String>,
    block_functions: Vec<BlockFunction>,
    depth: u32,
    for_await: bool,
    root: Root,
}

fn plain_function<'b, 'a>(stmt: &'b Statement<'a>) -> Option<&'b Function<'a>> {
    match stmt {
        Statement::FunctionDeclaration(f) if !f.r#async && !f.generator && f.id.is_some() => Some(f),
        _ => None,
    }
}

fn pattern_names(pattern: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.to_string()),
        BindingPattern::ObjectPattern(o) => {
            for property in &o.properties {
                pattern_names(&property.value, out);
            }
            if let Some(rest) = &o.rest {
                pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(a) => {
            for element in a.elements.iter().flatten() {
                pattern_names(element, out);
            }
            if let Some(rest) = &a.rest {
                pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => pattern_names(&a.left, out),
    }
}

impl<'s> Walker<'s> {
    fn replace(&mut self, lo: usize, hi: usize, text: impl Into<String>) {
        self.ops.push(Op { lo, hi, kind: OpKind::Replace(text.into(), None) });
    }

    fn block_function(&mut self, original: Range<usize>) -> usize {
        self.block_functions.push(BlockFunction { original, emitted: None });
        self.block_functions.len() - 1
    }

    fn insert(&mut self, pos: usize, parts: Vec<Part>) {
        self.ops.push(Op { lo: pos, hi: pos, kind: OpKind::Insert(parts) });
    }

    fn append_globals(&mut self, names: Vec<String>) {
        for name in names {
            if !self.globals.contains(&name) {
                self.globals.push(name);
            }
        }
    }

    fn declare(&mut self, pattern: &BindingPattern<'_>, assigned: bool) {
        let mut names = Vec::new();
        pattern_names(pattern, &mut names);
        for name in names {
            if assigned {
                self.assigned.insert(name.clone());
            }
            if !self.globals.contains(&name) {
                self.globals.push(name);
            }
        }
    }

    fn removal(&self, stmts: &[Statement<'_>], i: usize) -> &'static str {
        if i == 0 {
            return "";
        }
        let end = stmts[i - 1].span().end as usize;
        if end > 0 && self.src.as_bytes()[end - 1] == b';' { "" } else { ";" }
    }

    fn list(&mut self, stmts: &[Statement<'_>], kind: ListKind, block_start: usize) {
        // (name, id end, function end, block function id); a later declaration
        // of a name wins.
        let mut hoisted: Vec<(String, usize, usize, usize)> = Vec::new();
        let mut ids: Vec<Option<usize>> = vec![None; stmts.len()];
        if kind != ListKind::Body {
            for (i, stmt) in stmts.iter().enumerate() {
                if let Some(f) = plain_function(stmt) {
                    let id = f.id.as_ref().expect("plain function has a name");
                    let bf = self.block_function(f.span.start as usize..f.span.end as usize);
                    ids[i] = Some(bf);
                    let entry = (id.name.to_string(), id.span.end as usize, f.span.end as usize, bf);
                    match hoisted.iter_mut().find(|h| h.0 == entry.0) {
                        Some(slot) => *slot = entry,
                        None => hoisted.push(entry),
                    }
                }
            }
        }
        if !hoisted.is_empty() {
            let mut parts = vec![Part::Text(if kind == ListKind::Block { " let ".into() } else { "let ".into() })];
            for (n, (name, id_end, end, bf)) in hoisted.iter().enumerate() {
                if n > 0 {
                    parts.push(Part::Text(", ".into()));
                }
                parts.push(Part::Text(format!("{name} = ")));
                parts.push(Part::Mark(*bf, true));
                parts.push(Part::Text("function".into()));
                parts.push(Part::Src(*id_end, *end));
                parts.push(Part::Mark(*bf, false));
            }
            parts.push(Part::Text(if kind == ListKind::Block { ";".into() } else { "; ".into() }));
            let pos = if kind == ListKind::Block { block_start + 1 } else { stmts[0].span().start as usize };
            self.insert(pos, parts);
        }
        for (i, stmt) in stmts.iter().enumerate() {
            let span = stmt.span();
            self.root = Root { start: span.start as usize, end: span.end as usize, in_list: true };
            if ids[i].is_some() {
                let removal = self.removal(stmts, i);
                self.replace(span.start as usize, span.end as usize, removal);
                self.visit_statement(stmt);
                continue;
            }
            if let Statement::VariableDeclaration(d) = stmt {
                if d.kind == VariableDeclarationKind::Var && self.depth == 0 {
                    let removal = self.removal(stmts, i);
                    self.lower_var(d, Site::List { need_semi: removal == ";", removal });
                    continue;
                }
            }
            self.visit_statement(stmt);
        }
    }

    fn single(&mut self, stmt: &Statement<'_>, kind: Single, new_root: bool) {
        let span = stmt.span();
        if new_root {
            self.root = Root { start: span.start as usize, end: span.end as usize, in_list: false };
        }
        if let Some(f) = plain_function(stmt) {
            let id = f.id.as_ref().expect("plain function has a name");
            let bf = self.block_function(f.span.start as usize..f.span.end as usize);
            let head = format!("{{ let {} = ", id.name);
            let offset = head.len();
            self.ops.push(Op {
                lo: f.span.start as usize,
                hi: id.span.end as usize,
                kind: OpKind::Replace(format!("{head}function"), Some((bf, offset))),
            });
            self.insert(f.span.end as usize, vec![Part::Mark(bf, false), Part::Text("; }".into())]);
            self.visit_statement(stmt);
            return;
        }
        if kind == Single::Hoist && self.depth == 0 {
            if let Statement::VariableDeclaration(d) = stmt {
                if d.kind == VariableDeclarationKind::Var {
                    self.lower_var(d, Site::Single);
                    return;
                }
            }
        }
        self.visit_statement(stmt);
    }

    fn lower_var(&mut self, decl: &VariableDeclaration<'_>, site: Site) {
        let start = decl.span.start as usize;
        let kept: Vec<usize> = decl.declarations.iter().enumerate()
            .filter(|(_, d)| d.init.is_some()).map(|(i, _)| i).collect();
        for d in &decl.declarations {
            self.declare(&d.id, d.init.is_some());
        }
        if let (Some(&first), Some(&last)) = (kept.first(), kept.last()) {
            let ds = &decl.declarations;
            let first_start = ds[first].span.start as usize;
            let in_statement = !matches!(site, Site::ForInit);
            let paren = in_statement && matches!(ds[first].id, BindingPattern::ObjectPattern(_));
            let mut head = String::new();
            if let Site::List { need_semi: true, .. } = site {
                if matches!(ds[first].id, BindingPattern::ObjectPattern(_) | BindingPattern::ArrayPattern(_)) {
                    head.push(';');
                }
            }
            if paren {
                head.push('(');
            }
            self.replace(start, first_start, head);
            for j in first + 1..last {
                if ds[j].init.is_none() {
                    self.replace(ds[j].span.start as usize, ds[j + 1].span.start as usize, "");
                }
            }
            let last_end = ds[last].span.end as usize;
            let tail_end = ds[ds.len() - 1].span.end as usize;
            if tail_end > last_end || paren {
                self.replace(last_end, tail_end, if paren { ")" } else { "" });
            }
        } else {
            match site {
                Site::List { removal, .. } => self.replace(start, decl.span.end as usize, removal),
                Site::Single => self.replace(start, decl.span.end as usize, ";"),
                Site::ForInit => {}
            }
        }
        walk::walk_variable_declaration(self, decl);
    }

    fn lower_loop_head(&mut self, decl: &VariableDeclaration<'_>) {
        let Some(d) = decl.declarations.first() else { return };
        self.declare(&d.id, true);
        self.replace(decl.span.start as usize, d.id.span().start as usize, "");
        if let Some(init) = &d.init {
            // Annex B `for (var i = 0 in o)`: the initialiser runs first.
            let (id_end, d_end) = (d.id.span().end as usize, d.span.end as usize);
            self.replace(id_end, d_end, "");
            let mut parts = vec![
                Part::Src(d.id.span().start as usize, id_end),
                Part::Src(id_end, d_end),
                Part::Text("; ".into()),
            ];
            let root = self.root;
            if root.in_list {
                self.insert(root.start, parts);
            } else {
                parts.insert(0, Part::Text("{ ".into()));
                self.insert(root.start, parts);
                self.insert(root.end, vec![Part::Text(" }".into())]);
            }
            self.visit_expression(init);
        } else {
            walk::walk_variable_declaration(self, decl);
        }
    }

    fn render(&self, lo: usize, hi: usize, out: &mut String, marks: &mut Vec<Mark>) {
        let mut cursor = lo;
        for op in &self.ops {
            if op.lo < cursor || op.lo < lo || op.lo >= hi || op.hi > hi {
                continue;
            }
            if let OpKind::Replace(..) = op.kind {
                if op.lo == lo && op.hi == hi {
                    continue;
                }
            }
            out.push_str(&self.src[cursor..op.lo]);
            self.apply(op, out, marks);
            cursor = op.hi;
        }
        out.push_str(&self.src[cursor..hi]);
    }

    fn apply(&self, op: &Op, out: &mut String, marks: &mut Vec<Mark>) {
        match &op.kind {
            OpKind::Replace(text, start) => {
                if let Some((id, offset)) = start {
                    marks.push(Mark { id: *id, start: true, offset: out.len() + offset });
                }
                out.push_str(text);
            }
            OpKind::Insert(parts) => {
                for part in parts {
                    match part {
                        Part::Text(text) => out.push_str(text),
                        Part::Src(lo, hi) => self.render(*lo, *hi, out, marks),
                        Part::Mark(id, start) => marks.push(Mark { id: *id, start: *start, offset: out.len() }),
                    }
                }
            }
        }
    }

    fn finish(mut self, out: &mut NestedOut) {
        // Inserts sort ahead of replacements that start at the same offset;
        // equal keys keep their emission order.
        self.ops.sort_by_key(|op| (op.lo, usize::from(matches!(op.kind, OpKind::Replace(..))), op.hi));
        let mut consumed = 0usize;
        let mut starts: Vec<Option<TextPos>> = vec![None; self.block_functions.len()];
        let mut ends = starts.clone();
        for op in &self.ops {
            if op.lo < consumed {
                continue;
            }
            let mut text = String::new();
            let mut marks = Vec::new();
            self.apply(op, &mut text, &mut marks);
            consumed = op.hi;
            if op.lo == op.hi && text.is_empty() {
                continue;
            }
            let edit = out.edits.len();
            for mark in marks {
                let slot = if mark.start { &mut starts } else { &mut ends };
                slot[mark.id] = Some(TextPos { edit, offset: mark.offset });
            }
            out.edits.push(Edit { start: op.lo, end: op.hi, text });
        }
        for name in &self.globals {
            if !out.globals.contains(name) {
                out.globals.push(name.clone());
            }
            if !self.assigned.contains(name) && !out.bare.contains(name) {
                out.bare.push(name.clone());
            }
        }
        for (i, mut bf) in self.block_functions.into_iter().enumerate() {
            bf.emitted = starts[i].zip(ends[i]);
            out.block_functions.push(bf);
        }
        out.top_level_for_await |= self.for_await;
    }
}

impl<'a, 's> Visit<'a> for Walker<'s> {
    fn visit_block_statement(&mut self, it: &BlockStatement<'a>) {
        self.list(&it.body, ListKind::Block, it.span.start as usize);
    }

    fn visit_switch_statement(&mut self, it: &SwitchStatement<'a>) {
        self.visit_expression(&it.discriminant);
        for case in &it.cases {
            if let Some(test) = &case.test {
                self.visit_expression(test);
            }
            self.list(&case.consequent, ListKind::Case, case.span.start as usize);
        }
    }

    fn visit_function_body(&mut self, it: &FunctionBody<'a>) {
        for directive in &it.directives {
            if directive.expression.value == "use strict" {
                self.replace(directive.span.start as usize, directive.span.end as usize, "");
            }
        }
        self.list(&it.statements, ListKind::Body, it.span.start as usize);
    }

    fn visit_string_literal(&mut self, it: &StringLiteral<'a>) {
        let (lo, hi) = (it.span.start as usize, it.span.end as usize);
        let raw = &self.src[lo..hi];
        if raw.len() >= 2 && raw.starts_with('\'') && !raw.contains(['"', '\\']) && !raw.contains('\n') {
            self.replace(lo, hi, format!("\"{}\"", &raw[1..raw.len() - 1]));
        }
    }

    fn visit_numeric_literal(&mut self, it: &NumericLiteral<'a>) {
        let raw = &self.src[it.span.start as usize..it.span.end as usize];
        let bytes = raw.as_bytes();
        if bytes.len() > 1 && bytes[0] == b'0' && bytes[1].is_ascii_digit() {
            self.replace(it.span.start as usize, it.span.end as usize, it.value.to_string());
        }
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if it.arguments.is_empty() {
            let callee_end = it.callee.span().end as usize;
            let end = it.span.end as usize;
            let tail = &self.src[callee_end..end];
            let empty = tail.trim().strip_prefix('(').and_then(|t| t.strip_suffix(')')).is_some_and(|t| t.trim().is_empty());
            let next = self.src[end..].trim_start().chars().next();
            if empty && !matches!(next, Some('.' | '[' | '(' | '`' | '?')) {
                self.replace(callee_end, end, "");
            }
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_static_block(&mut self, it: &StaticBlock<'a>) {
        self.depth += 1;
        self.list(&it.body, ListKind::Body, it.span.start as usize);
        self.depth -= 1;
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        self.depth += 1;
        walk::walk_function(self, it, flags);
        self.depth -= 1;
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        self.depth += 1;
        walk::walk_arrow_function_expression(self, it);
        self.depth -= 1;
    }

    fn visit_if_statement(&mut self, it: &IfStatement<'a>) {
        self.visit_expression(&it.test);
        self.single(&it.consequent, Single::Cond, true);
        if let Some(alternate) = &it.alternate {
            self.single(alternate, Single::Cond, true);
        }
    }

    fn visit_while_statement(&mut self, it: &WhileStatement<'a>) {
        self.visit_expression(&it.test);
        self.single(&it.body, Single::Cond, true);
    }

    fn visit_do_while_statement(&mut self, it: &DoWhileStatement<'a>) {
        self.single(&it.body, Single::Cond, true);
        self.visit_expression(&it.test);
    }

    fn visit_with_statement(&mut self, it: &WithStatement<'a>) {
        self.visit_expression(&it.object);
        self.single(&it.body, Single::Hoist, true);
    }

    fn visit_labeled_statement(&mut self, it: &LabeledStatement<'a>) {
        self.single(&it.body, Single::Hoist, false);
    }

    fn visit_for_statement(&mut self, it: &ForStatement<'a>) {
        let head_declared = self.globals.len();
        match &it.init {
            Some(ForStatementInit::VariableDeclaration(d))
                if d.kind == VariableDeclarationKind::Var && self.depth == 0 =>
            {
                self.lower_var(d, Site::ForInit);
            }
            Some(init) => self.visit_for_statement_init(init),
            None => {}
        }
        let head: Vec<String> = self.globals.split_off(head_declared);
        if let Some(test) = &it.test {
            self.visit_expression(test);
        }
        if let Some(update) = &it.update {
            self.visit_expression(update);
        }
        self.single(&it.body, Single::Hoist, true);
        self.append_globals(head);
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        let head_declared = self.globals.len();
        match &it.left {
            ForStatementLeft::VariableDeclaration(d)
                if d.kind == VariableDeclarationKind::Var && self.depth == 0 =>
            {
                self.lower_loop_head(d);
            }
            left => self.visit_for_statement_left(left),
        }
        let head: Vec<String> = self.globals.split_off(head_declared);
        self.visit_expression(&it.right);
        self.single(&it.body, Single::Hoist, true);
        self.append_globals(head);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if it.r#await && self.depth == 0 {
            self.for_await = true;
        }
        let head_declared = self.globals.len();
        match &it.left {
            ForStatementLeft::VariableDeclaration(d)
                if d.kind == VariableDeclarationKind::Var && self.depth == 0 =>
            {
                self.lower_loop_head(d);
            }
            left => self.visit_for_statement_left(left),
        }
        let head: Vec<String> = self.globals.split_off(head_declared);
        self.visit_expression(&it.right);
        self.single(&it.body, Single::Hoist, true);
        self.append_globals(head);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    fn lower(src: &str) -> (String, NestedOut) {
        const HEAD: &str = "async function __w(){";
        let wrapped = format!("{HEAD}{src}\n}}");
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, &wrapped, SourceType::script()).parse();
        assert!(parsed.diagnostics.is_empty(), "{src}: {:?}", parsed.diagnostics);
        let Statement::FunctionDeclaration(wrapper) = &parsed.program.body[0] else { unreachable!() };
        let mut out = NestedOut::default();
        for stmt in &wrapper.body.as_ref().unwrap().statements {
            collect_nested(&wrapped, stmt, &mut out);
        }
        let mut text = String::new();
        let mut cursor = HEAD.len();
        for edit in &out.edits {
            assert!(edit.start >= cursor, "overlapping edits in {src}: {:?}", out.edits);
            text.push_str(&wrapped[cursor..edit.start]);
            text.push_str(&edit.text);
            cursor = edit.end;
        }
        text.push_str(&wrapped[cursor..wrapped.len() - 2]);
        for edit in &mut out.edits {
            edit.start -= HEAD.len();
            edit.end -= HEAD.len();
        }
        for bf in &mut out.block_functions {
            bf.original = bf.original.start - HEAD.len()..bf.original.end - HEAD.len();
        }
        (text, out)
    }

    fn check(src: &str, want: &str, globals: &[&str]) {
        let (text, out) = lower(src);
        assert_eq!(text, want, "source: {src}");
        assert_eq!(out.globals, globals, "globals of {src}");
    }

    #[test]
    fn nested_var_becomes_assignment() {
        check("if (a) { var x = 1; }", "if (a) { x = 1; }", &["x"]);
        check("if (a) { var a1 = 1, b, c = 2; }", "if (a) { a1 = 1, c = 2; }", &["a1", "b", "c"]);
        check("if (a) { var b, c = 2; }", "if (a) { c = 2; }", &["b", "c"]);
        check("if (a) { var b; }", "if (a) {  }", &["b"]);
        check("{ var a = 1; var b; var c = 3; }", "{ a = 1;  c = 3; }", &["a", "b", "c"]);
        check("try { var t = 1 } catch (e) { var e = 2 } finally { var w }",
            "try { t = 1 } catch (e) { e = 2 } finally {  }", &["t", "e", "w"]);
        check("switch (1) { case 1: var s = 2; var q; break; }",
            "switch (1) { case 1: s = 2;  break; }", &["s", "q"]);
    }

    #[test]
    fn nested_var_with_destructuring() {
        check("if (1) { var {a, b: [c, d = 2], ...r} = o; }",
            "if (1) { ({a, b: [c, d = 2], ...r} = o); }", &["a", "c", "d", "r"]);
        check("if (1) { f(); var [a] = o; }", "if (1) { f(); [a] = o; }", &["a"]);
        check("if (1) { var x = 1, [a] = o; }", "if (1) { x = 1, [a] = o; }", &["x", "a"]);
    }

    #[test]
    fn single_statement_bodies() {
        check("if (a) var v = 1; else var u = 2;", "if (a) var v = 1; else var u = 2;", &[]);
        check("while (a) var v = 1;", "while (a) var v = 1;", &[]);
        check("do var v = 1; while (0)", "do var v = 1; while (0)", &[]);
        check("for (;;) var z = 1;", "for (;;) z = 1;", &["z"]);
        check("for (;;) var z;", "for (;;) ;", &["z"]);
        check("with (o) var z = 1;", "with (o) z = 1;", &["z"]);
        check("label: var x = 1;", "label: x = 1;", &["x"]);
        check("if (a) label: var [x] = o;", "if (a) label: [x] = o;", &["x"]);
    }

    #[test]
    fn loop_headers() {
        check("for (var i = 0, j = 1; i < 2; i++) {}", "for (i = 0, j = 1; i < 2; i++) {}", &["i", "j"]);
        check("for (var i, j = 1;;) break;", "for (j = 1;;) break;", &["i", "j"]);
        check("for (var i, j;;) break;", "for (var i, j;;) break;", &["i", "j"]);
        check("for (var [a = 1, {b}] = [], z = 2;;) break;", "for ([a = 1, {b}] = [], z = 2;;) break;", &["a", "b", "z"]);
        check("for (var k in o) {}", "for (k in o) {}", &["k"]);
        check("for (var [a, b] of c) {}", "for ([a, b] of c) {}", &["a", "b"]);
        check("for (var {a} of c) var z = a;", "for ({a} of c) z = a;", &["z", "a"]);
        check("for (let [a] of c) { var q = a }", "for (let [a] of c) { q = a }", &["q"]);
        check("for (const x of y) {}", "for (const x of y) {}", &[]);
        check("for (var i = 0 in o);", "i = 0; for (i in o);", &["i"]);
        check("if (a) for (var i = 0 in o);", "if (a) { i = 0; for (i in o); }", &["i"]);
        let (text, out) = lower("for await (var z of q) {}");
        assert_eq!(text, "for await (z of q) {}");
        assert!(out.top_level_for_await);
        let (_, out) = lower("async function f() { for await (var z of q) {} }");
        assert!(!out.top_level_for_await);
    }

    #[test]
    fn block_functions_become_let() {
        check("if (a) { function f() { return 1 } }", "if (a) { let f = function() { return 1 };  }", &[]);
        check("if (a) { g(); function f(){} h(); function k(x){} }",
            "if (a) { let f = function(){}, k = function(x){}; g();  h();  }", &[]);
        check("if (a) { function f(){ return 1 } function f(){ return 2 } }",
            "if (a) { let f = function(){ return 2 };  ; }", &[]);
        check("if (a) { async function f(){} function* g(){} }", "if (a) { async function f(){} function* g(){} }", &[]);
        check("if (a) function f(){}", "if (a) { let f = function(){}; }", &[]);
        check("label: function f(){}", "label: { let f = function(){}; }", &[]);
        check("switch (1) { case 1: a(); function f(){} case 2: g(); function h(){} }",
            "switch (1) { case 1: let f = function(){}; a();  case 2: let h = function(){}; g();  }", &[]);
    }

    #[test]
    fn block_functions_inside_functions_and_nesting() {
        check("function w() { function a(){} if (1) { function f(){} } }",
            "function w() { function a(){} if (1) { let f = function(){};  } }", &[]);
        check("x = { m() { { function n(){} } } };", "x = { m() { { let n = function(){};  } } };", &[]);
        check("function w() { if (1) { var v = 1; } }", "function w() { if (1) { var v = 1; } }", &[]);
        check("class A { static { function s(){} { function t(){} } } }",
            "class A { static { function s(){} { let t = function(){};  } } }", &[]);
        check("if (1) { function f() { if (2) { function g(){} } } }",
            "if (1) { let f = function() { if (2) { let g = function(){};  } };  }", &[]);
        check("if (1) { var v = function () { { function g(){} } }; }",
            "if (1) { v = function () { { let g = function(){};  } }; }", &["v"]);
    }

    #[test]
    fn bare_and_block_function_facts() {
        let (_, out) = lower("if (1) { var a; var b = 1; function f(){} }");
        assert_eq!(out.globals, ["a", "b"]);
        assert_eq!(out.bare, ["a"]);
        assert_eq!(out.block_functions.len(), 1);
        let src = "if (1) { var a; var b = 1; function f(){} }";
        assert_eq!(&src[out.block_functions[0].original.clone()], "function f(){}");
    }

    fn emitted(src: &str, out: &NestedOut, bf: &BlockFunction) -> Option<String> {
        let (start, end) = bf.emitted?;
        let first = &out.edits[start.edit];
        if start.edit == end.edit {
            return Some(first.text[start.offset..end.offset].to_string());
        }
        let last = &out.edits[end.edit];
        Some(format!("{}{}{}", &first.text[start.offset..], &src[first.end..last.start], &last.text[..end.offset]))
    }

    #[test]
    fn block_function_expression_positions() {
        let (_, out) = lower("if (1) { a(); function f(x) { return x } b(); function g(){} }");
        let src = "if (1) { a(); function f(x) { return x } b(); function g(){} }";
        let texts: Vec<_> = out.block_functions.iter().map(|bf| emitted(src, &out, bf).unwrap()).collect();
        assert_eq!(texts, ["function(x) { return x }", "function(){}"]);
        assert_eq!(&src[out.block_functions[1].original.clone()], "function g(){}");

        let src = "if (1) function h(y) { return y }";
        let (_, out) = lower(src);
        assert_eq!(emitted(src, &out, &out.block_functions[0]).unwrap(), "function(y) { return y }");

        let src = "if (1) { function f() { if (2) { function g(){} } } function f(){} }";
        let (_, out) = lower(src);
        let texts: Vec<_> = out.block_functions.iter().map(|bf| emitted(src, &out, bf)).collect();
        assert_eq!(texts, [None, Some("function(){}".to_string()), None]);
        let src = "if (1) { function f() { if (2) { function g(){} } } }";
        let (_, out) = lower(src);
        let texts: Vec<_> = out.block_functions.iter().map(|bf| emitted(src, &out, bf).unwrap()).collect();
        assert_eq!(texts[0], "function() { if (2) { let g = function(){};  } }");
        assert_eq!(texts[1], "function(){}");
    }

    #[test]
    fn edits_are_sorted_and_disjoint() {
        let (_, out) = lower("for (var i = 0;;) { var a = 1; if (a) { function f(){} var b } }");
        for pair in out.edits.windows(2) {
            assert!(pair[0].end <= pair[1].start, "{:?}", out.edits);
        }
    }

    const PRELUDE: &str = "var o = {a: 1, b: [2, 3], c: 5, d: {e: 6}}; var arr = [10, 20, 30]; \
        var pairs = [[1, 2], [3, 4]]; function gen() { return 7 }";

    const CORPUS: &[(&str, &str)] = &[
        ("if (arr) { var x = 1; }", "[typeof x, x]"),
        ("if (!arr) { var x = 1; }", "[typeof x, x]"),
        ("if (arr) { var x = 1, y, z = 3; }", "[x, y, z]"),
        ("if (arr) { var y; }", "[typeof y, y]"),
        (";{ var a1 = 1; var b1 = a1 + 1; }", "[a1, b1]"),
        (";{ var a1 = 1; var a1 = a1 + 5; }", "[a1]"),
        ("for (var i = 0; i < 3; i++) { var sq = i * i; }", "[i, sq]"),
        ("for (var i = 0, j = 10; i < j; i += 4) {}", "[i, j]"),
        ("for (var i, j = 1; j < 3; j++) {}", "[typeof i, j]"),
        ("for (var i; false;) {}", "[typeof i]"),
        ("for (var i = 0; i < 2; i++) var z = i;", "[i, z]"),
        ("for (var k in o) { var last = k; }", "[k, last]"),
        ("for (var k in o) var cnt = (typeof cnt === 'number' ? cnt : 0) + 1;", "[k, cnt]"),
        ("for (var v of arr) { var s = (typeof s === 'number' ? s : 0) + v; }", "[v, s]"),
        ("for (var [p, q] of pairs) { var t = (typeof t === 'number' ? t : 0) + p * q; }", "[p, q, t]"),
        ("for (var {a: aa, d: {e: ee}} of [o]) {}", "[aa, ee]"),
        ("for (var [m = 5, n = 6] of [[1]]) {}", "[m, n]"),
        ("for (var [m, ...rest] of [[1, 2, 3]]) {}", "[m, rest]"),
        ("for (var [a2, b2] = [1, 2], c2 = 3; false;) {}", "[a2, b2, c2]"),
        ("for (var i = 7 in {x: 1}); ", "[i]"),
        ("for (var i = 7 in {}); ", "[i]"),
        ("if (arr) for (var i = 7 in {x: 1});", "[i]"),
        ("for (let [a] of pairs) { var from_let = a; }", "[from_let, typeof a]"),
        ("for (const x of arr) { var cx = x; }", "[cx]"),
        ("outer: for (var i = 0; i < 3; i++) { for (var j = 0; j < 3; j++) { if (j == 1) continue outer; var hit = [i, j]; } }", "[i, j, hit]"),
        ("do { var d1 = 1 } while (0)", "[d1]"),
        ("while (!window_never) { var w1 = 1; break; }", "[w1]"),
        ("if (arr) var v1 = 1; else var u1 = 2;", "[typeof v1, typeof u1]"),
        ("while (arr) { var inner = 1; break }", "[inner]"),
        ("if (arr) {} else var x = 1", "[typeof x]"),
        ("label: var lx = 1;", "[lx]"),
        ("label2: var ly;", "[typeof ly]"),
        ("with (o) var a = 99;", "[o.a, typeof a]"),
        ("try { var t1 = 1; throw 1 } catch (e) { var t2 = e + 1 } finally { var t3 = 3 }", "[t1, t2, t3]"),
        ("try { throw 1 } catch (e) { var e = 5; var after = e }", "[typeof e, after]"),
        ("try { throw {a: 1} } catch ({a}) { var from_catch = a; var a2 = 2 }", "[from_catch, a2]"),
        ("switch (2) { case 1: var s1 = 1; case 2: var s2 = 2; case 3: var s3; break; default: var s4 = 4 }", "[typeof s1, s2, typeof s3, typeof s4]"),
        ("if (arr) { var { a: xa, b: [xb, xc = 9], ...xr } = o; }", "[xa, xb, xc, xr]"),
        ("if (arr) { var [e1, e2 = 4, ...e3] = [1, undefined, 3, 4]; }", "[e1, e2, e3]"),
        ("if (arr) { var { [`k${1}`]: dyn = 8 } = {}; }", "[dyn]"),
        ("if (arr) { var f1 = function () { return 1 }; var c1 = class { }; var ar = () => 2; }", "[f1.name, c1.name, ar.name, f1(), ar()]"),
        ("if (arr) { var n1 = 1, [n2] = [2], {n3} = {n3: 3}; }", "[n1, n2, n3]"),
        ("if (arr) { gen()\n var [g1] = [8]\n }", "[g1]"),
        ("if (arr) { gen()\n var {g2} = {g2: 9}\n }", "[g2]"),
        ("if (arr) { gen()\n var g3\n gen() }", "[typeof g3]"),
        ("if (arr) { var g4 = 1\n var g5\n ;[g4] = [3] }", "[g4, typeof g5]"),
        ("if (arr) { var k1 = 1\n var nope\n(function () { k1 = 5 })() }", "[k1, typeof nope]"),
        ("if (arr) { var k2 = 1\n function nf() {}\n(function () { k2 = 5 })() }", "[k2, typeof nf]"),
        ("lbl: for (var i = 1 in {x: 1}) { break lbl }", "[i]"),
        ("if (arr) { function bf() { return 1 } }", "[typeof bf]"),
        ("if (arr) { function bf() { return 1 } var r = bf(); }", "[typeof bf, r]"),
        ("if (arr) { var r = typeof bf; function bf() { return 1 } }", "[r]"),
        ("if (arr) { var r1 = bf(); var r2 = bf2(); function bf() { return 1 } function bf2() { return 2 } }", "[r1, r2]"),
        ("if (arr) { function bf() { return 1 } function bf() { return 2 } var r = bf(); }", "[r]"),
        ("if (arr) { async function af() { return 1 } var p = af(); }", "[typeof af, p instanceof Promise]"),
        ("if (arr) { function* gf() { yield 1 } var gv = [...gf()]; }", "[typeof gf, gv]"),
        ("if (arr) { var r = typeof ag; async function ag() {} }", "[r, typeof ag]"),
        ("if (arr) function sf() { return 3 }", "[typeof sf]"),
        ("if (arr) { function self() { return typeof self } var r = self(); self = 1; var r2 = self; }", "[r, r2]"),
        ("lbl: function lf() {}", "[typeof lf]"),
        ("switch (1) { case 1: var r = typeof sw; function sw() {} case 2: var r2 = sw(); }", "[typeof r, typeof sw]"),
        ("switch (2) { case 1: function sw() { return 1 } break; case 2: var r = typeof sw; function sw2() { return 2 } }", "[r, typeof sw, typeof sw2]"),
        ("try { function tf() { return 1 } var r = tf() } catch (e) { function tg() {} } finally { function th() { return 3 } var r2 = th() }", "[r, r2, typeof tf]"),
        ("for (var i = 0; i < 2; i++) { function lp() { return i } var seen = lp(); }", "[seen, typeof lp]"),
        ("if (arr) { function outerf() { if (1) { function innerf() { return 5 } return innerf() } } var r = outerf(); }", "[r]"),
        ("var topf = function () { if (1) { var loc = 1; function innerf() { return 2 } return loc + innerf() } }; if (arr) { var r = topf(); }", "[r, typeof loc, typeof innerf]"),
        ("if (arr) { var h = { m() { { function n() { return 4 } return n() } } }; var r = h.m(); }", "[r]"),
        ("if (arr) { class K { static { function s() { return 1 } K.v = s() } m() { if (1) { function q() { return 2 } return q() } } } var kv = [K.v, new K().m()]; }", "[kv]"),
        ("if (arr) { var vv = function () { var inner = 1; if (1) { var inner2 = 2 } return [inner, inner2] }; var r = vv(); }", "[r, typeof inner, typeof inner2]"),
        ("if (arr) { var h2 = () => { { function z() { return 6 } return z() } }; var r = h2(); }", "[r]"),
        ("if (arr) { var wrapped = [1, 2].map(function (x) { { function dbl(y) { return y * 2 } } return dbl(x) }); }", "[wrapped]"),
        ("if (arr) { var fx = function () { return fx.name }; var nm = fx(); }", "[nm]"),
        ("if (arr) { function ff() { return ff } var same = ff() === ff; }", "[same]"),
    ];

    const ASYNC_CORPUS: &[(&str, &str)] = &[
        ("for await (var z of [1, Promise.resolve(2)]) { var zl = z; }", "[z, zl]"),
        ("if (arr) { var aw = await Promise.resolve(5); }", "[aw]"),
        ("for await (var [a, b] of [[1, 2]]) {}", "[a, b]"),
        ("for (var i = await 1; i < 3; i++) { var lastI = i }", "[i, lastI]"),
        ("if (arr) { var r = await (async () => { if (1) { function f() { return 3 } return f() } })(); }", "[r]"),
    ];

    const DRIVER: &str = r#"
const vm = require('node:vm');
const cases = JSON.parse(require('node:fs').readFileSync(process.argv[2], 'utf8'));
const T = new Bun.Transpiler({ loader: 'js', replMode: true });
async function run(code, prelude, probe) {
  const ctx = vm.createContext({ console });
  vm.runInContext(prelude, ctx);
  let error = null;
  try { await vm.runInContext(code, ctx); } catch (e) { error = e && e.name; }
  const seen = vm.runInContext(`(() => { try { return JSON.stringify(${probe}) } catch (e) { return 'ERR:' + e.name } })()`, ctx);
  return { error, seen };
}
const results = [];
for (const c of cases) {
  let oracle;
  try { oracle = await run(T.transformSync(c.snippet), c.prelude, c.probe); }
  catch (e) { oracle = { transpile: String(e) }; }
  let ours;
  try { ours = await run(c.ours, c.prelude, c.probe); } catch (e) { ours = { transpile: String(e) }; }
  results.push({ snippet: c.snippet, oracle, ours });
}
console.log(JSON.stringify(results));
"#;

    fn bun() -> Option<std::path::PathBuf> {
        let candidates = [
            crate::runtime_env::var_os("BUN").map(std::path::PathBuf::from),
            crate::platform::home_dir().map(|home| home.join(".bun/bin/bun")),
            Some("bun".into()),
        ];
        candidates.into_iter().flatten()
            .find(|p| std::process::Command::new(p).arg("--version").output().is_ok_and(|o| o.status.success()))
    }

    #[test]
    fn matches_bun_repl_mode_semantics() {
        let Some(bun) = bun() else {
            eprintln!("SKIP matches_bun_repl_mode_semantics: bun is not installed (set BUN to its path)");
            return;
        };
        let mut cases = Vec::new();
        for (snippet, probe) in CORPUS.iter().chain(ASYNC_CORPUS) {
            let (text, out) = lower(snippet);
            let ours = format!("var {};\n(async () => {{\n{}\n}})();", out.globals.join(", "), text)
                .replacen("var ;", "", 1);
            cases.push(serde_json::json!({
                "snippet": snippet, "probe": probe, "prelude": PRELUDE, "ours": ours,
            }));
        }
        let dir = crate::runtime_env::temp_dir().join(format!("transform-nested-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("driver.js"), DRIVER).unwrap();
        std::fs::write(dir.join("cases.json"), serde_json::to_vec(&cases).unwrap()).unwrap();
        let output = std::process::Command::new(&bun)
            .arg(dir.join("driver.js")).arg(dir.join("cases.json")).output().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(output.status.success(), "driver failed: {}", String::from_utf8_lossy(&output.stderr));
        let results: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(results.len(), cases.len());
        let mut failures = Vec::new();
        for (result, case) in results.iter().zip(&cases) {
            if result["oracle"] != result["ours"] || result["oracle"].get("transpile").is_some() {
                failures.push(format!("{}\n  ours code: {}\n  oracle: {}\n  ours:   {}",
                    result["snippet"], case["ours"], result["oracle"], result["ours"]));
            }
        }
        assert!(failures.is_empty(), "{} of {} differ from Bun:\n{}", failures.len(), cases.len(), failures.join("\n"));
    }
}
