use std::collections::HashSet;

use oxc_ast::ast::{
    ArrowFunctionExpression, AwaitExpression, BindingPattern, BlockStatement, Expression, ForOfStatement,
    FormalParameter, Function, ReturnStatement, StaticBlock, Statement, StringLiteral, SwitchCase, TemplateLiteral,
    UnaryOperator, VariableDeclarationKind,
};
use oxc_ast::AstKind;
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::Semantic;
use oxc_span::GetSpan;
use oxc_syntax::scope::ScopeFlags;

use super::diagnostics::{Kind, Lexer};

#[derive(Default)]
pub(super) struct Scan {
    pub top_level_awaits: Vec<usize>,
    pub sync_awaits: Vec<usize>,
    pub top_level_returns: Vec<usize>,
    pub static_block_returns: Vec<usize>,
    pub params: HashSet<usize>,
    pub block_functions: Vec<(usize, usize, usize)>,
    pub duplicate_params: Vec<(usize, String)>,
    pub octal_escapes: Vec<(usize, &'static str, usize)>,
}

struct Walker<'s> {
    src: &'s str,
    base: usize,
    async_stack: Vec<bool>,
    in_static_block: bool,
    out: Scan,
}

fn pattern_bindings(pattern: &BindingPattern<'_>, base: usize, out: &mut Vec<(usize, String)>) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => out.push((id.span.start as usize - base, id.name.to_string())),
        BindingPattern::AssignmentPattern(p) => pattern_bindings(&p.left, base, out),
        BindingPattern::ObjectPattern(p) => {
            for property in &p.properties {
                pattern_bindings(&property.value, base, out);
            }
            if let Some(rest) = &p.rest {
                pattern_bindings(&rest.argument, base, out);
            }
        }
        BindingPattern::ArrayPattern(p) => {
            for element in p.elements.iter().flatten() {
                pattern_bindings(element, base, out);
            }
            if let Some(rest) = &p.rest {
                pattern_bindings(&rest.argument, base, out);
            }
        }
    }
}

fn pattern_starts(pattern: &BindingPattern<'_>, base: usize, out: &mut HashSet<usize>) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.span.start as usize - base);
        }
        BindingPattern::AssignmentPattern(p) => pattern_starts(&p.left, base, out),
        BindingPattern::ObjectPattern(p) => {
            for property in &p.properties {
                pattern_starts(&property.value, base, out);
            }
            if let Some(rest) = &p.rest {
                pattern_starts(&rest.argument, base, out);
            }
        }
        BindingPattern::ArrayPattern(p) => {
            for element in p.elements.iter().flatten() {
                pattern_starts(element, base, out);
            }
            if let Some(rest) = &p.rest {
                pattern_starts(&rest.argument, base, out);
            }
        }
    }
}

fn octal_escape(raw: &str) -> Option<(usize, &'static str, bool)> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let Some(&first) = bytes.get(i + 1) else { break };
        if !(b'0'..=b'7').contains(&first) {
            i += 2;
            continue;
        }
        let mut run = 1;
        while run < 3 && bytes.get(i + 1 + run).is_some_and(|b| (b'0'..=b'7').contains(b)) {
            run += 1;
        }
        let next = bytes.get(i + 1 + run).copied();
        if matches!(next, Some(b'8' | b'9')) {
            return Some((i, "Invalid legacy octal literal", false));
        }
        if first == b'0' && run == 1 {
            i += 2;
            continue;
        }
        if run < 3 {
            return Some((i, "Syntax Error", true));
        }
        i += 1 + run;
    }
    None
}

impl<'a, 's> Visit<'a> for Walker<'s> {
    fn visit_string_literal(&mut self, it: &StringLiteral<'a>) {
        let raw = &self.src[it.span.start as usize..it.span.end as usize];
        if let Some((at, message, at_literal)) = octal_escape(raw) {
            let start = it.span.start as usize - self.base;
            self.out.octal_escapes.push((if at_literal { start } else { start + at }, message, start));
        }
    }

    fn visit_template_literal(&mut self, it: &TemplateLiteral<'a>) {
        let raw = &self.src[it.span.start as usize..it.span.end as usize];
        if let Some((at, message, at_literal)) = octal_escape(raw) {
            let start = it.span.start as usize - self.base;
            self.out.octal_escapes.push((if at_literal { start } else { start + at }, message, start));
        }
        walk::walk_template_literal(self, it);
    }

    fn visit_block_statement(&mut self, it: &BlockStatement<'a>) {
        for statement in &it.body {
            if let Statement::FunctionDeclaration(function) = statement {
                if !function.r#async && !function.generator {
                    if let Some(id) = &function.id {
                        self.out.block_functions.push((
                            id.span.start as usize - self.base,
                            it.span.start as usize - self.base,
                            it.span.end as usize - self.base,
                        ));
                    }
                }
            }
        }
        walk::walk_block_statement(self, it);
    }

    fn visit_switch_case(&mut self, it: &SwitchCase<'a>) {
        walk::walk_switch_case(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        let mut bound = Vec::new();
        for parameter in &it.params.items {
            pattern_bindings(&parameter.pattern, self.base, &mut bound);
        }
        if let Some(rest) = &it.params.rest {
            pattern_bindings(&rest.rest.argument, self.base, &mut bound);
        }
        self.out.params.extend(bound.iter().map(|(start, _)| *start));
        for (index, (start, name)) in bound.iter().enumerate() {
            if bound[..index].iter().any(|(_, earlier)| earlier == name) {
                self.out.duplicate_params.push((*start, name.clone()));
            }
        }
        self.async_stack.push(it.r#async);
        let static_block = std::mem::replace(&mut self.in_static_block, false);
        walk::walk_function(self, it, flags);
        self.in_static_block = static_block;
        self.async_stack.pop();
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        self.async_stack.push(it.r#async);
        let static_block = std::mem::replace(&mut self.in_static_block, false);
        walk::walk_arrow_function_expression(self, it);
        self.in_static_block = static_block;
        self.async_stack.pop();
    }

    fn visit_static_block(&mut self, it: &StaticBlock<'a>) {
        let static_block = std::mem::replace(&mut self.in_static_block, true);
        walk::walk_static_block(self, it);
        self.in_static_block = static_block;
    }

    fn visit_formal_parameter(&mut self, it: &FormalParameter<'a>) {
        pattern_starts(&it.pattern, self.base, &mut self.out.params);
        walk::walk_formal_parameter(self, it);
    }

    fn visit_await_expression(&mut self, it: &AwaitExpression<'a>) {
        let start = it.span.start as usize - self.base;
        match self.async_stack.last() {
            None => self.out.top_level_awaits.push(start),
            Some(false) => self.out.sync_awaits.push(start),
            Some(true) => {}
        }
        walk::walk_await_expression(self, it);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if it.r#await && self.async_stack.is_empty() {
            let mut lexer = Lexer::new(self.src, it.span.start as usize);
            let mut keyword = None;
            while let Some(token) = lexer.next() {
                if token.kind == Kind::Ident && &self.src[token.start..token.end] == "await" {
                    keyword = Some(token.start);
                    break;
                }
            }
            if let Some(start) = keyword {
                self.out.top_level_awaits.push(start - self.base);
            }
        }
        walk::walk_for_of_statement(self, it);
    }

    fn visit_return_statement(&mut self, it: &ReturnStatement<'a>) {
        if self.async_stack.is_empty() {
            let start = it.span.start as usize - self.base;
            if self.in_static_block {
                self.out.static_block_returns.push(start);
            } else {
                self.out.top_level_returns.push(start);
            }
        }
        walk::walk_return_statement(self, it);
    }
}

pub(super) fn scan(src: &str, program: &oxc_ast::ast::Program<'_>, base: usize) -> Scan {
    let mut walker = Walker { src, base, async_stack: Vec::new(), in_static_block: false, out: Scan::default() };
    // The first statement is the synthetic async arrow; its body is the submission.
    if let Some(oxc_ast::ast::Statement::ExpressionStatement(statement)) = program.body.first() {
        if let Expression::ParenthesizedExpression(parenthesized) = &statement.expression {
            if let Expression::ArrowFunctionExpression(arrow) = &parenthesized.expression {
                if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) = &arrow.body {
                    walk::walk_function_body(&mut walker, body);
                }
            }
        }
    }
    walker.out
}

fn folded(init: &Expression<'_>) -> bool {
    match init {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::TemplateLiteral(template) => template.expressions.is_empty(),
        Expression::ParenthesizedExpression(inner) => folded(&inner.expression),
        Expression::Identifier(identifier) => matches!(identifier.name.as_str(), "undefined" | "NaN" | "Infinity"),
        Expression::UnaryExpression(unary) => match unary.operator {
            UnaryOperator::UnaryNegation => matches!(&unary.argument, Expression::NumericLiteral(_)),
            UnaryOperator::Typeof => matches!(
                &unary.argument,
                Expression::NumericLiteral(_)
                    | Expression::StringLiteral(_)
                    | Expression::BooleanLiteral(_)
                    | Expression::NullLiteral(_)
            ),
            _ => false,
        },
        _ => false,
    }
}

pub(super) fn const_assignments(semantic: &Semantic<'_>, base: usize) -> Vec<(usize, String, bool)> {
    let scoping = semantic.scoping();
    let nodes = semantic.nodes();
    let mut found: Vec<(usize, String, bool)> = Vec::new();
    let writes_of = |symbol| -> Vec<usize> {
        scoping
            .get_resolved_references(symbol)
            .filter(|reference| reference.is_write())
            .map(|reference| nodes.get_node(reference.node_id()).kind().span().start as usize - base)
            .collect()
    };
    let consts = || scoping.symbol_ids().filter(|&symbol| scoping.symbol_flags(symbol).is_const_variable());
    let first_write = consts().flat_map(writes_of).min();
    let root = scoping.root_scope_id();
    for symbol in consts() {
        let writes = writes_of(symbol);
        if writes.is_empty() {
            continue;
        }
        let top_level = scoping.scope_parent_id(scoping.symbol_scope_id(symbol)) == Some(root);
        let mut simple_statement_const: Option<(bool, usize)> = None;
        let mut id = scoping.symbol_declaration(symbol);
        loop {
            if let AstKind::VariableDeclarator(declarator) = nodes.kind(id) {
                let simple = matches!(declarator.id, BindingPattern::BindingIdentifier(_));
                let statement_level = match nodes.parent_kind(id) {
                    AstKind::VariableDeclaration(declaration) if declaration.kind == VariableDeclarationKind::Const => {
                        !matches!(
                            nodes.parent_kind(nodes.parent_id(id)),
                            AstKind::ForStatement(_) | AstKind::ForInStatement(_) | AstKind::ForOfStatement(_)
                        )
                    }
                    _ => false,
                };
                let end = declarator.span.end as usize - base;
                let after_first_error = top_level && first_write.is_some_and(|first| end > first);
                let folds = simple && statement_level && !after_first_error && declarator.init.as_ref().is_some_and(folded);
                simple_statement_const = Some((folds, end));
                break;
            }
            let parent = nodes.parent_id(id);
            if parent == id {
                break;
            }
            id = parent;
        }
        let name = scoping.symbol_name(symbol);
        for at in writes {
            let folded_value = simple_statement_const.is_some_and(|(folds, end)| folds && end <= at);
            found.push((at, name.to_owned(), folded_value));
        }
    }
    found.sort_by_key(|(at, _, _)| *at);
    found
}
