use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, BindingPattern, CallExpression, Declaration, Expression, ForStatementLeft, FormalParameters, IdentifierReference,
    ObjectExpression, ObjectPropertyKind, Program, PropertyKey, Statement, VariableDeclarationKind, VariableDeclarator,
};
use oxc_ast::AstKind;
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_semantic::{NodeId, Semantic, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType};

const FOLLOWED: usize = 8;

const LISTED_NAMES: usize = 512;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Read {
    Unread,
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    Regex { source: String, flags: String },
    List(Vec<Read>),
    Loop(Vec<Read>),
    Object(Vec<(Option<String>, Option<Read>)>),
}

#[derive(Clone, Debug)]
pub(crate) struct Hook {
    pub pattern: String,
    pub matcher: Option<Read>,
    pub has_catch: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ModuleScan {
    pub hooks: Vec<Hook>,
    pub calls: BTreeSet<String>,
    pub registers: BTreeMap<String, BTreeSet<String>>,
    pub unread_registers: BTreeSet<String>,
    pub env_reads: BTreeSet<String>,
    pub env_writes: BTreeSet<String>,
    pub state_reads: BTreeSet<(String, String)>,
    pub state_writes: BTreeSet<(String, String)>,
    named_hosts: BTreeSet<String>,
    unread_hosts: BTreeSet<String>,
    pub validation_error: Option<String>,
}

impl ModuleScan {
    pub(crate) fn state(&self) -> serde_json::Value {
        let refs = |keys: &BTreeSet<(String, String)>| keys.iter()
            .map(|(plugin, key)| serde_json::json!({"plugin": plugin, "key": key})).collect::<Vec<_>>();
        serde_json::json!({"reads": refs(&self.state_reads), "writes": refs(&self.state_writes)})
    }

    pub(crate) fn hosts(&self) -> serde_json::Value {
        serde_json::json!({"named": self.named_hosts, "unread": self.unread_hosts})
    }
}

pub(super) fn host_of(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str().filter(|host| !host.contains("${"))?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

pub(crate) fn is_registered_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

pub(crate) fn scan_files(plugin: &str, files: &[std::path::PathBuf]) -> Result<ModuleScan, String> {
    let mut scan = ModuleScan::default();
    for path in files {
        let source = std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
        if let Some(refusal) = crate::hooks_module_depth::nesting_refusal(plugin, path, &source) {
            return Err(refusal);
        }
        scan_source(plugin, path, &source, &mut scan)?;
    }
    for (noun, names) in &mut scan.registers {
        if names.len() > LISTED_NAMES {
            names.clear();
            scan.unread_registers.insert(noun.clone());
        }
    }
    Ok(scan)
}

fn source_type(path: &Path) -> SourceType {
    match crate::mods::transform::loader_for(path) {
        crate::mods::transform::Loader::Ts => SourceType::ts(),
        crate::mods::transform::Loader::Tsx => SourceType::tsx(),
        crate::mods::transform::Loader::Jsx => SourceType::jsx(),
        crate::mods::transform::Loader::Js => SourceType::mjs(),
    }
    .with_module(true)
}

fn scan_source(plugin: &str, path: &Path, source: &str, scan: &mut ModuleScan) -> Result<(), String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type(path)).parse();
    if let Some(error) = (&parsed.diagnostics).into_iter().next() {
        return Err(format!("{}: {}", path.display(), error.message));
    }
    let program = &parsed.program;
    let semantic = SemanticBuilder::new().with_build_nodes(true).build(program).semantic;
    let on_names = register_params(&program.body);
    let names = Names { semantic: &semantic, program, on_names: &on_names };
    let mut reader = Reader { names, dollars: HashSet::new(), caught: HashSet::new(), scan, invalid: None };
    reader.visit_program(program);
    if let Some((offset, reason)) = reader.invalid {
        let line = source.as_bytes()[..offset as usize].iter().filter(|&&b| b == b'\n').count() + 1;
        scan.validation_error.get_or_insert_with(|| crate::hooks_module_depth::refusal(plugin, path, Some(line), None, &reason));
    }
    Ok(())
}

// Inspect the lowered calls so JSX and hand-written h(Client, ...) use the
// same allowlist. Never resolve a path supplied by a running render hook.
pub(super) fn names_client(compiled: &str, module: &str) -> bool {
    struct Clients<'s> {
        module: &'s str,
        found: bool,
    }
    impl<'a> Visit<'a> for Clients<'_> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            let name = |expression: &Expression<'_>, name: &str| match expression.get_inner_expression() {
                Expression::Identifier(id) => id.name == name,
                Expression::StaticMemberExpression(member) => member.property.name == name,
                _ => false,
            };
            let arg = |index| call.arguments.get(index).and_then(Argument::as_expression);
            let props = if name(&call.callee, "Client") {
                arg(0)
            } else if name(&call.callee, "h") && arg(0).is_some_and(|tag| name(tag, "Client") || literal_text(tag).as_deref() == Some("Client")) {
                arg(1)
            } else {
                None
            };
            if let Some(Expression::ObjectExpression(object)) = props.map(Expression::get_inner_expression) {
                let last = object.properties.iter().rev().find(|p| spread_or_computed(p) || key_is(p, "module"));
                if let Some(ObjectPropertyKind::ObjectProperty(property)) = last.filter(|p| key_is(p, "module")) {
                    self.found |= literal_text(&property.value).as_deref() == Some(self.module);
                }
            }
            if !self.found {
                walk::walk_call_expression(self, call);
            }
        }
    }
    let arena = Allocator::default();
    let parsed = Parser::new(&arena, compiled, SourceType::mjs()).parse();
    let mut clients = Clients { module, found: false };
    clients.visit_program(&parsed.program);
    clients.found
}

fn first_param(params: &FormalParameters<'_>) -> Option<SymbolId> {
    let BindingPattern::BindingIdentifier(binding) = &params.items.first()?.pattern else { return None };
    binding.symbol_id.get()
}

fn register_params(body: &[Statement<'_>]) -> HashSet<SymbolId> {
    let mut names = HashSet::new();
    for statement in body {
        let Statement::ExportDeclaration(export) = statement else { continue };
        match &export.declaration {
            oxc_ast::ast::Declaration::FunctionDeclaration(function) if function.id.as_ref().is_some_and(|id| id.name.as_str() == "register") => {
                names.extend(first_param(&function.params));
            }
            oxc_ast::ast::Declaration::VariableDeclaration(declaration) => {
                for declarator in &declaration.declarations {
                    if binding_name(&declarator.id).as_deref() != Some("register") {
                        continue;
                    }
                    match declarator.init.as_ref().map(Expression::get_inner_expression) {
                        Some(Expression::ArrowFunctionExpression(arrow)) => names.extend(first_param(&arrow.params)),
                        Some(Expression::FunctionExpression(function)) => names.extend(first_param(&function.params)),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    names
}

fn binding_name(pattern: &BindingPattern<'_>) -> Option<String> {
    match pattern {
        BindingPattern::BindingIdentifier(identifier) => Some(identifier.name.as_str().to_string()),
        _ => None,
    }
}

fn literal_text(expression: &Expression<'_>) -> Option<String> {
    match expression.get_inner_expression() {
        Expression::StringLiteral(literal) => literal.value.as_str().map(str::to_string),
        Expression::TemplateLiteral(template) => template.single_quasi().and_then(|text| text.as_str().map(str::to_string)),
        _ => None,
    }
}

fn computed(key: &PropertyKey<'_>) -> bool {
    !matches!(
        key,
        PropertyKey::StaticIdentifier(_) | PropertyKey::StaticStringLiteral(_) | PropertyKey::StaticNumericLiteral(_) | PropertyKey::StaticBigIntLiteral(_)
            | PropertyKey::PrivateIdentifier(_)
    )
}

fn spread_or_computed(property: &ObjectPropertyKind<'_>) -> bool {
    match property {
        ObjectPropertyKind::SpreadProperty(_) => true,
        ObjectPropertyKind::ObjectProperty(property) => computed(&property.key),
        ObjectPropertyKind::MethodProperty(method) => computed(&method.key) || method.kind.is_accessor(),
    }
}

fn key_is(property: &ObjectPropertyKind<'_>, key: &str) -> bool {
    let written = match property {
        ObjectPropertyKind::ObjectProperty(property) => &property.key,
        ObjectPropertyKind::MethodProperty(method) => &method.key,
        ObjectPropertyKind::SpreadProperty(_) => return false,
    };
    written.is_specific_id(key) || matches!(written, PropertyKey::Identifier(name) if name.name == key) || written.is_specific_string_literal(key)
}

fn accessor_or_proto(object: &ObjectExpression<'_>) -> bool {
    let proto = |key: &PropertyKey<'_>| !computed(key) && key.is_specific_static_name("__proto__");
    object.properties.iter().any(|property| match property {
        ObjectPropertyKind::ObjectProperty(property) => !property.shorthand && proto(&property.key),
        ObjectPropertyKind::MethodProperty(method) => method.kind.is_accessor() || proto(&method.key),
        ObjectPropertyKind::SpreadProperty(_) => false,
    })
}

#[derive(Default)]
struct Spelled {
    name: Option<Option<String>>,
    aliases: Option<Option<Vec<String>>>,
}

enum Named<'a> {
    Value(&'a Expression<'a>),
    Loop(Vec<Read>),
    Unread,
}

#[derive(Clone, Copy)]
struct Names<'s, 'a> {
    semantic: &'s Semantic<'a>,
    program: &'a Program<'a>,
    on_names: &'s HashSet<SymbolId>,
}

impl<'a> Names<'_, 'a> {
    fn symbol_of(&self, identifier: &IdentifierReference<'_>) -> Option<SymbolId> {
        let reference = identifier.reference_id.get()?;
        self.semantic.scoping().get_reference(reference).symbol_id()
    }

    fn declarator(&self, symbol: SymbolId) -> Option<(NodeId, &'a VariableDeclarator<'a>)> {
        let nodes = self.semantic.nodes();
        let mut id = self.semantic.scoping().symbol_declaration(symbol);
        for _ in 0..3 {
            if let AstKind::VariableDeclarator(declarator) = nodes.kind(id) {
                let plain = matches!(&declarator.id, BindingPattern::BindingIdentifier(binding) if binding.symbol_id.get() == Some(symbol));
                return plain.then_some((id, declarator));
            }
            id = nodes.parent_id(id);
        }
        None
    }

    fn declared_value(&self, identifier: &IdentifierReference<'_>) -> Option<&'a Expression<'a>> {
        let symbol = self.symbol_of(identifier)?;
        let (id, declarator) = self.declarator(symbol)?;
        let nodes = self.semantic.nodes();
        let statement_id = nodes.parent_id(id);
        let AstKind::VariableDeclaration(statement) = nodes.kind(statement_id) else { return None };
        let holder_id = nodes.parent_id(statement_id);
        let (exported, holder) = match nodes.kind(holder_id) {
            AstKind::ExportDeclaration(_) => (true, nodes.parent_kind(holder_id)),
            holder => (false, holder),
        };
        let top = matches!(holder, AstKind::Program(_));
        let in_body = top || !exported && matches!(holder, AstKind::BlockStatement(_) | AstKind::FunctionBody(_) | AstKind::StaticBlock(_));
        let readable = match statement.kind {
            VariableDeclarationKind::Const => in_body,
            VariableDeclarationKind::Var => top && !exported && !self.semantic.scoping().symbol_is_mutated(symbol),
            _ => false,
        };
        if readable { declarator.init.as_ref() } else { None }
    }

    fn follow<'e>(&self, expression: &'e Expression<'a>) -> Option<&'e Expression<'a>>
    where
        'a: 'e,
    {
        let mut value = expression.get_inner_expression();
        for _ in 0..FOLLOWED {
            let Expression::Identifier(identifier) = value else { break };
            value = self.declared_value(identifier)?.get_inner_expression();
        }
        Some(value)
    }

    fn text(&self, expression: &Expression<'a>) -> Option<String> {
        self.follow(expression).and_then(literal_text)
    }

    fn state_reference(&self, arg: &Expression<'a>) -> Option<(String, String)> {
        let Expression::ObjectExpression(object) = self.follow(arg)? else { return None };
        let mut plugin = None;
        let mut key = None;
        for item in &object.properties {
            let ObjectPropertyKind::ObjectProperty(field) = item else { return None };
            if key_is(item, "plugin") {
                plugin = literal_text(&field.value);
            } else if key_is(item, "key") {
                key = literal_text(&field.value);
            }
        }
        Some((plugin?, key?))
    }

    fn spelled(&self, expression: &Expression<'a>, depth: usize) -> Spelled {
        let mut spelled = Spelled::default();
        let Some(Expression::ObjectExpression(object)) = self.follow(expression) else { return spelled };
        if depth > FOLLOWED {
            return spelled;
        }
        for property in &object.properties {
            if let ObjectPropertyKind::SpreadProperty(spread) = property {
                let inner = self.spelled(&spread.argument, depth + 1);
                if inner.name.is_some() {
                    spelled.name = inner.name;
                }
                if inner.aliases.is_some() {
                    spelled.aliases = inner.aliases;
                }
                continue;
            }
            if spread_or_computed(property) {
                continue;
            }
            let value = match property {
                ObjectPropertyKind::ObjectProperty(property) => Some(&property.value),
                _ => None,
            };
            if key_is(property, "name") {
                spelled.name = Some(value.and_then(|value| self.text(value)));
            } else if key_is(property, "aliases") {
                spelled.aliases = Some(value.and_then(|value| self.aliases(value)));
            }
        }
        spelled
    }

    fn aliases(&self, expression: &Expression<'a>) -> Option<Vec<String>> {
        let Some(Expression::ArrayExpression(array)) = self.follow(expression) else { return None };
        if array.elements.len() > FOLLOWED {
            return None;
        }
        array.elements.iter().map(|element| element.as_expression().and_then(|element| self.text(element))).collect()
    }

    fn top_level_const(&self, name: &str) -> Option<(SymbolId, &'a Expression<'a>)> {
        self.program.body.iter().find_map(|statement| {
            let declaration = match statement {
                Statement::VariableDeclaration(declaration) => declaration,
                Statement::ExportDeclaration(export) => match &export.declaration {
                    Declaration::VariableDeclaration(declaration) => declaration,
                    _ => return None,
                },
                _ => return None,
            };
            if declaration.kind != VariableDeclarationKind::Const {
                return None;
            }
            declaration.declarations.iter().find_map(|declarator| match (&declarator.id, &declarator.init) {
                (BindingPattern::BindingIdentifier(binding), Some(init)) if binding.name == name => binding.symbol_id.get().map(|symbol| (symbol, init)),
                _ => None,
            })
        })
    }

    fn matcher_value(&self, identifier: &IdentifierReference<'_>) -> Named<'a> {
        let scoping = self.semantic.scoping();
        if let Some(symbol) = self.symbol_of(identifier) {
            if scoping.symbol_scope_id(symbol) != scoping.root_scope_id() {
                return self.loop_values(symbol, identifier).map_or(Named::Unread, Named::Loop);
            }
        }
        let Some((symbol, init)) = self.top_level_const(identifier.name.as_str()) else { return Named::Unread };
        match init.get_inner_expression() {
            Expression::StringLiteral(_) | Expression::NumericLiteral(_) | Expression::BooleanLiteral(_) | Expression::NullLiteral(_) | Expression::Identifier(_) => Named::Value(init),
            Expression::TemplateLiteral(template) if template.expressions.is_empty() => Named::Value(init),
            Expression::ObjectExpression(_) | Expression::ArrayExpression(_) | Expression::RegExpLiteral(_) if self.sealed(symbol, &mut Vec::new()) => Named::Value(init),
            _ => Named::Unread,
        }
    }

    fn loop_values(&self, symbol: SymbolId, identifier: &IdentifierReference<'_>) -> Option<Vec<Read>> {
        let nodes = self.semantic.nodes();
        let (id, _) = self.declarator(symbol)?;
        let statement_id = nodes.parent_id(id);
        let AstKind::VariableDeclaration(statement) = nodes.kind(statement_id) else { return None };
        let AstKind::ForOfStatement(each) = nodes.parent_kind(statement_id) else { return None };
        let ForStatementLeft::VariableDeclaration(left) = &each.left else { return None };
        let body = each.body.span();
        let inside = (body.start..body.end).contains(&identifier.span.start);
        if statement.kind != VariableDeclarationKind::Const || statement.declarations.len() != 1 || left.span != statement.span || !inside {
            return None;
        }
        let Expression::ArrayExpression(array) = each.right.get_inner_expression() else { return None };
        let name = identifier.name.as_str();
        let imported = self.program.body.iter().any(|statement| matches!(statement, Statement::ImportDeclaration(import)
            if import.specifiers.as_ref().is_some_and(|specifiers| specifiers.iter().any(|specifier| specifier.local().name == name))));
        if imported {
            return None;
        }
        let mut values: Vec<Read> = Vec::new();
        for element in &array.elements {
            let value = match element.as_expression()?.get_inner_expression() {
                text @ (Expression::StringLiteral(_) | Expression::TemplateLiteral(_)) => Read::Str(literal_text(text)?),
                Expression::NumericLiteral(number) => Read::Num(number.value),
                Expression::BooleanLiteral(boolean) => Read::Bool(boolean.value),
                _ => return None,
            };
            if !values.contains(&value) {
                values.push(value);
            }
        }
        Some(values)
    }

    fn sealed(&self, symbol: SymbolId, visiting: &mut Vec<SymbolId>) -> bool {
        if visiting.contains(&symbol) {
            return false;
        }
        let nodes = self.semantic.nodes();
        let Some((id, _)) = self.declarator(symbol) else { return false };
        if matches!(nodes.parent_kind(nodes.parent_id(id)), AstKind::ExportDeclaration(_)) {
            return false;
        }
        let reads: Vec<NodeId> = self.semantic.scoping().get_resolved_references(symbol).filter(|reference| reference.is_read()).map(|reference| reference.node_id()).collect();
        visiting.push(symbol);
        let sealed = !reads.is_empty() && reads.into_iter().all(|read| self.held_as_matcher(read, visiting));
        visiting.pop();
        sealed
    }

    fn held_as_matcher(&self, read: NodeId, visiting: &mut Vec<SymbolId>) -> bool {
        let nodes = self.semantic.nodes();
        let mut child = read;
        loop {
            let parent = nodes.parent_id(child);
            if parent == child {
                return false;
            }
            let climbs = match nodes.kind(parent) {
                AstKind::ArrayExpression(_)
                | AstKind::ParenthesizedExpression(_)
                | AstKind::TSAsExpression(_)
                | AstKind::TSSatisfiesExpression(_)
                | AstKind::TSNonNullExpression(_) => true,
                AstKind::ObjectProperty(property) => property.value.span() == nodes.kind(child).span(),
                AstKind::ObjectExpression(object) => matches!(nodes.kind(child), AstKind::ObjectProperty(_)) && !accessor_or_proto(object),
                _ => false,
            };
            if climbs {
                child = parent;
                continue;
            }
            let value = nodes.kind(child).span();
            return match nodes.kind(parent) {
                AstKind::VariableDeclarator(declarator) => {
                    let top_const = matches!(nodes.parent_kind(parent), AstKind::VariableDeclaration(statement) if statement.kind == VariableDeclarationKind::Const)
                        && matches!(nodes.parent_kind(nodes.parent_id(parent)), AstKind::Program(_) | AstKind::ExportDeclaration(_));
                    let symbol = match &declarator.id {
                        BindingPattern::BindingIdentifier(binding) => binding.symbol_id.get(),
                        _ => None,
                    };
                    top_const && declarator.init.as_ref().is_some_and(|init| init.span() == value) && symbol.is_some_and(|symbol| self.sealed(symbol, visiting))
                }
                AstKind::CallExpression(call) => self.is_hook_call(call) && call.arguments.len() >= 3 && call.arguments[1].span() == value,
                _ => false,
            };
        }
    }

    fn is_on(&self, id: &IdentifierReference<'_>) -> bool {
        if self.on_names.is_empty() {
            id.name == "on"
        } else {
            self.symbol_of(id).is_some_and(|symbol| self.on_names.contains(&symbol))
        }
    }

    fn is_hook_call(&self, call: &CallExpression<'_>) -> bool {
        matches!(call.callee.get_inner_expression(), Expression::Identifier(callee) if self.is_on(callee))
            && call.arguments.first().and_then(Argument::as_expression).and_then(literal_text).is_some()
    }

    fn read(&self, expression: &Expression<'a>, seen: &[String]) -> Read {
        let mut value = expression.get_inner_expression();
        let mut seen = seen.to_vec();
        while let Expression::Identifier(identifier) = value {
            let name = identifier.name.as_str();
            if seen.iter().any(|followed| followed == name) {
                return Read::Unread;
            }
            match self.matcher_value(identifier) {
                Named::Value(init) => {
                    seen.push(name.to_string());
                    value = init.get_inner_expression();
                }
                Named::Loop(values) => return Read::Loop(values),
                Named::Unread => return Read::Unread,
            }
        }
        match value {
            Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => literal_text(value).map_or(Read::Unread, Read::Str),
            Expression::NumericLiteral(number) => Read::Num(number.value),
            Expression::BooleanLiteral(boolean) => Read::Bool(boolean.value),
            Expression::NullLiteral(_) => Read::Null,
            Expression::RegExpLiteral(regex) => Read::Regex { source: regex.regex.pattern.text.as_str().to_string(), flags: regex.regex.flags.to_string() },
            Expression::ArrayExpression(array) => Read::List(array.elements.iter().map(|element| match element {
                ArrayExpressionElement::SpreadElement(_) | ArrayExpressionElement::Elision(_) => Read::Unread,
                element => element.as_expression().map_or(Read::Unread, |element| self.read(element, &seen)),
            }).collect()),
            Expression::ObjectExpression(object) => Read::Object(object.properties.iter().map(|property| match property {
                ObjectPropertyKind::ObjectProperty(property) => {
                    let key = property.key.literal_name().and_then(|name| name.as_str().map(str::to_string));
                    (key, Some(self.read(&property.value, &seen)))
                }
                ObjectPropertyKind::MethodProperty(method) => (method.key.literal_name().and_then(|name| name.as_str().map(str::to_string)), Some(Read::Unread)),
                ObjectPropertyKind::SpreadProperty(_) => (None, None),
            }).collect()),
            _ => Read::Unread,
        }
    }
}

fn argument_description(arg: Option<&Expression<'_>>) -> String {
    match arg.map(Expression::get_inner_expression) {
        None => "no argument".into(),
        Some(Expression::Identifier(id)) => format!("the variable {}", id.name),
        Some(Expression::NumericLiteral(n)) => format!("the literal {}", n.value),
        Some(Expression::StringLiteral(s)) => format!("the literal {}", serde_json::json!(s.value.as_str())),
        Some(Expression::BooleanLiteral(b)) => format!("the literal {}", b.value),
        Some(Expression::NullLiteral(_)) => "the literal null".into(),
        Some(Expression::ObjectExpression(_)) => "an object whose plugin or key is not a string literal".into(),
        Some(Expression::StaticMemberExpression(_) | Expression::ComputedMemberExpression(_)) => "a member read".into(),
        Some(Expression::CallExpression(_)) => "a call".into(),
        Some(Expression::ArrayExpression(_)) => "a ArrayExpression".into(),
        Some(Expression::BinaryExpression(expr)) if expr.operator.as_str() == "+" => "a concatenation".into(),
        Some(Expression::TemplateLiteral(_)) => "a template with a substitution".into(),
        Some(_) => "an expression".into(),
    }
}

struct Reader<'s, 'a> {
    names: Names<'s, 'a>,
    dollars: HashSet<SymbolId>,
    caught: HashSet<u32>,
    scan: &'s mut ModuleScan,
    invalid: Option<(u32, String)>,
}

impl<'a> Reader<'_, 'a> {
    fn on_call(&mut self, call: &CallExpression<'a>) {
        let Some(pattern) = call.arguments.first().and_then(Argument::as_expression).and_then(literal_text) else { return };
        let matcher = (call.arguments.len() >= 3).then(|| call.arguments[1].as_expression().map_or(Read::Unread, |matcher| self.names.read(matcher, &[])));
        let hook = call.arguments.last().and_then(Argument::as_expression).map(Expression::get_inner_expression);
        let params = match hook {
            Some(Expression::ArrowFunctionExpression(arrow)) => Some(&*arrow.params),
            Some(Expression::FunctionExpression(function)) => Some(&*function.params),
            _ => None,
        };
        if let Some(dollar) = params.and_then(first_param) {
            self.dollars.insert(dollar);
        }
        self.scan.hooks.push(Hook { pattern, matcher, has_catch: self.caught.contains(&call.span.start) });
    }

    fn dollar_call(&mut self, call: &CallExpression<'a>) {
        let Expression::StaticMemberExpression(method) = call.callee.get_inner_expression() else { return };
        let Expression::StaticMemberExpression(noun) = method.object.get_inner_expression() else { return };
        let Expression::Identifier(dollar) = noun.object.get_inner_expression() else { return };
        if !self.names.symbol_of(dollar).is_some_and(|symbol| self.dollars.contains(&symbol)) {
            return;
        }
        let (noun, method) = (noun.property.name.as_str(), method.property.name.as_str());
        self.scan.calls.insert(format!("{noun}.{method}"));
        if noun == "http" && matches!(method, "fetch" | "stream") {
            let url = call.arguments.first().and_then(Argument::as_expression).and_then(|arg| self.names.text(arg));
            if let Some(host) = url.as_deref().and_then(host_of) {
                self.scan.named_hosts.insert(host);
            } else {
                self.scan.unread_hosts.insert(format!("{noun}.{method}"));
            }
        }
        if matches!(noun, "env" | "state") && matches!(method, "get" | "set") {
            let arg = call.arguments.first().and_then(Argument::as_expression);
            let requirement = if noun == "env" {
                if let Some(name) = arg.and_then(literal_text) {
                    let names = if method == "get" { &mut self.scan.env_reads } else { &mut self.scan.env_writes };
                    names.insert(name);
                    return;
                }
                "a literal name as its first argument, so the variables a module reads and writes can be listed"
            } else {
                if let Some(key) = arg.and_then(|expr| self.names.state_reference(expr)) {
                    let keys = if method == "get" { &mut self.scan.state_reads } else { &mut self.scan.state_writes };
                    keys.insert(key);
                    return;
                }
                r#"a reference whose plugin and key are string literals ({ plugin: "p", key: "k" }, written there or in a const of this file; only id may be computed, and not a gate's), so the values a module reads and writes can be listed"#
            };
            self.invalid.get_or_insert_with(|| (call.span.start, format!("$.{noun}.{method} takes {requirement} (got {})", argument_description(arg))));
        }
        if method == "register" && ["command", "tool", "agent"].contains(&noun) {
            self.register_call(noun, call);
        }
    }

    fn register_call(&mut self, noun: &str, call: &CallExpression<'a>) {
        let argument = call.arguments.first().and_then(Argument::as_expression);
        let spelled = argument.map(|argument| self.names.spelled(argument, 0)).unwrap_or_default();
        let aliases_read = matches!(spelled.aliases, Some(Some(_)));
        let mut unread = false;
        let mut listed = Vec::new();
        for spelling in std::iter::once(spelled.name.flatten().unwrap_or_default()).chain(spelled.aliases.flatten().unwrap_or_default()) {
            if is_registered_name(&spelling) {
                listed.push(spelling);
            } else {
                unread = true;
            }
        }
        match argument.map(Expression::get_inner_expression) {
            Some(Expression::ObjectExpression(object)) if !object.properties.iter().any(spread_or_computed) => {
                let aliases_written = |property: &ObjectPropertyKind<'_>| {
                    aliases_read && matches!(property, ObjectPropertyKind::ObjectProperty(property) if matches!(property.value.get_inner_expression(), Expression::ArrayExpression(_)))
                };
                unread |= object.properties.iter().any(|property| key_is(property, "__proto__") || key_is(property, "aliases") && !aliases_written(property));
            }
            _ => unread = true,
        }
        self.scan.registers.entry(noun.to_string()).or_default().extend(listed);
        if unread {
            self.scan.unread_registers.insert(noun.to_string());
        }
    }
}

impl<'a> Visit<'a> for Reader<'_, 'a> {
    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if self.invalid.is_some() {
            return;
        }
        let Some(reference_id) = id.reference_id.get() else { return };
        let reference = self.names.semantic.scoping().get_reference(reference_id);
        let Some(symbol) = reference.symbol_id() else { return };
        let on = self.names.on_names.contains(&symbol);
        if !on && !self.dollars.contains(&symbol) {
            return;
        }
        let nodes = self.names.semantic.nodes();
        let parent = nodes.parent_id(reference.node_id());
        let reason = match nodes.kind(parent) {
            AstKind::VariableDeclarator(_) | AstKind::StaticMemberExpression(_) | AstKind::ReturnStatement(_) if on => {
                format!("\"{}\" is used other than as a call or an argument to a function of the module's own (bound, spread or read)", id.name)
            }
            _ if on => return,
            AstKind::VariableDeclarator(_) => "$ itself is bound to a name (bound, passed, spread, returned or read)".into(),
            AstKind::ReturnStatement(_) => "$ itself is returned (bound, passed, spread, returned or read)".into(),
            AstKind::IfStatement(_) => "$ itself is used in a IfStatement (bound, passed, spread, returned or read)".into(),
            AstKind::StaticMemberExpression(noun) => {
                let outer = nodes.parent_id(parent);
                match nodes.kind(outer) {
                    AstKind::StaticMemberExpression(event) if matches!(nodes.parent_kind(outer), AstKind::VariableDeclarator(_)) =>
                        format!("$.{}.{} is used as a value (an event of $ bound, passed or read) instead of called", noun.property.name, event.property.name),
                    AstKind::VariableDeclarator(_) => format!("$.{} is used as a value (a noun of $ bound, passed or read)", noun.property.name),
                    _ => return,
                }
            }
            AstKind::CallExpression(call) => {
                let Expression::Identifier(callee) = call.callee.get_inner_expression() else { return };
                if self.names.symbol_of(callee).is_some_and(|s| self.names.semantic.scoping().symbol_scope_id(s) == self.names.semantic.scoping().root_scope_id()) {
                    return;
                }
                format!("$ is passed to \"{}\", which is not a function declared at the top of this file (a function declaration, or a const bound to one), nor one imported from a file of the module's own; $ is followed nowhere else", callee.name)
            }
            _ => return,
        };
        self.invalid = Some((id.span.start, reason));
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::StaticMemberExpression(member) = call.callee.get_inner_expression() {
            if member.property.name.as_str() == "catch" {
                if let Expression::CallExpression(inner) = member.object.get_inner_expression() {
                    self.caught.insert(inner.span.start);
                }
            }
        }
        if let Expression::Identifier(callee) = call.callee.get_inner_expression() {
            if self.names.is_on(callee) {
                self.on_call(call);
            }
        }
        self.dollar_call(call);
        walk::walk_call_expression(self, call);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanned(source: &str) -> ModuleScan {
        let mut scan = ModuleScan::default();
        scan_source("test", Path::new("hooks/register.ts"), source, &mut scan).unwrap();
        scan
    }

    #[test]
    fn hooks_calls_and_registered_names_are_read_from_the_literals() {
        let scan = scanned("export const register = (on) => {\n\
              on('tool.call', { tool: 'Bash' }, async ($, e, next) => { await $.fs.read('a'); return next(e) }).catch(($, e, next) => next(e))\n\
              on('session.start', async (api, e, next) => {\n\
                await api.command.register({ name: 'deploy', aliases: ['ship'] })\n\
                await api.tool.register({ name: someName, description: 'x' })\n\
                await api.agent.register({ name: 'helper', prompt: 'p' })\n\
                return next(e)\n\
              })\n\
            }\n");
        assert_eq!(scan.hooks.iter().map(|hook| (hook.pattern.as_str(), hook.has_catch)).collect::<Vec<_>>(), [("tool.call", true), ("session.start", false)]);
        assert_eq!(scan.hooks[0].matcher, Some(Read::Object(vec![(Some("tool".into()), Some(Read::Str("Bash".into())))])));
        assert_eq!(scan.calls.iter().map(String::as_str).collect::<Vec<_>>(), ["agent.register", "command.register", "fs.read", "tool.register"]);
        assert_eq!(scan.registers["command"].iter().map(String::as_str).collect::<Vec<_>>(), ["deploy", "ship"]);
        assert_eq!(scan.registers["agent"].iter().map(String::as_str).collect::<Vec<_>>(), ["helper"]);
        assert!(scan.registers["tool"].is_empty());
        assert_eq!(scan.unread_registers.iter().map(String::as_str).collect::<Vec<_>>(), ["tool"]);
    }

    #[test]
    fn registered_names_are_followed_through_consts_and_spreads() {
        let scan = scanned("const NAME = 'deploy'\n\
            const BASE = { name: 'base', aliases: ['b'] }\n\
            const ALIASES = ['ship', 'go']\n\
            export const register = (on) => {\n\
              on('session.start', async ($, e, next) => {\n\
                await $.command.register({ name: NAME, aliases: ['ship'] })\n\
                await $.agent.register({ ...BASE, prompt: 'p' })\n\
                await $.tool.register({ name: 'scan', aliases: ALIASES })\n\
                return next(e)\n\
              })\n\
            }\n");
        let names = |noun: &str| scan.registers[noun].iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(names("command"), ["deploy", "ship"]);
        assert_eq!(names("agent"), ["b", "base"]);
        assert_eq!(names("tool"), ["go", "scan", "ship"]);
        assert_eq!(scan.unread_registers.iter().map(String::as_str).collect::<Vec<_>>(), ["agent", "tool"]);

        let scan = scanned("let LATER = 'later'\n\
            export const register = (on) => {\n\
              on('session.start', async ($, e, next) => {\n\
                const LOCAL = 'local'\n\
                await $.command.register({ name: LATER })\n\
                await $.tool.register({ name: 'scan', aliases: ['ok', other] })\n\
                await $.agent.register({ name: LOCAL })\n\
                return next(e)\n\
              })\n\
            }\n");
        assert!(scan.registers["command"].is_empty());
        assert_eq!(scan.registers["tool"].iter().map(String::as_str).collect::<Vec<_>>(), ["scan"]);
        assert_eq!(scan.registers["agent"].iter().map(String::as_str).collect::<Vec<_>>(), ["local"]);
        assert_eq!(scan.unread_registers.iter().map(String::as_str).collect::<Vec<_>>(), ["command", "tool"]);
    }

    #[test]
    fn more_than_512_names_list_none() {
        let root = std::env::temp_dir().join(format!("scan-cap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let calls: String = (0..=512).map(|index| format!("    await $.command.register({{ name: 'c{index}' }})\n")).collect();
        let entry = root.join("register.ts");
        std::fs::write(&entry, format!("export const register = (on) => {{\n  on('session.start', async ($, e, next) => {{\n{calls}    await $.tool.register({{ name: 'one' }})\n    return next(e)\n  }})\n}}\n")).unwrap();
        let scan = scan_files("tool", std::slice::from_ref(&entry)).unwrap();
        assert!(scan.registers["command"].is_empty());
        assert_eq!(scan.registers["tool"].iter().map(String::as_str).collect::<Vec<_>>(), ["one"]);
        assert_eq!(scan.unread_registers.iter().map(String::as_str).collect::<Vec<_>>(), ["command"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn matcher_names_follow_sealed_consts_and_loops() {
        let scan = scanned("const PROMPT = 'Prompt'\n\
            const ENTER = { component: PROMPT, key: 'return' }\n\
            const SHARED = { component: 'Pane' }\n\
            export const register = (on) => {\n\
              on('ui.key', ENTER, ($, e, next) => next(e))\n\
              on('ui.key', SHARED, ($, e, next) => next(e))\n\
              console.log(SHARED)\n\
              for (const component of ['Pane', 'Pane', 'Prompt']) {\n\
                on('ui.key', { component }, ($, e, next) => next(e))\n\
              }\n\
            }\n");
        let key = |key: &str| Some(key.to_string());
        assert_eq!(scan.hooks[0].matcher, Some(Read::Object(vec![(key("component"), Some(Read::Str("Prompt".into()))), (key("key"), Some(Read::Str("return".into())))])));
        assert_eq!(scan.hooks[1].matcher, Some(Read::Unread));
        assert_eq!(scan.hooks[2].matcher, Some(Read::Object(vec![(key("component"), Some(Read::Loop(vec![Read::Str("Pane".into()), Read::Str("Prompt".into())])))])));
    }
}
