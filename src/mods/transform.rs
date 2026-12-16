use std::collections::HashSet;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrowFunctionExpression, BindingPattern, Class, ClassElement, Declaration, ExportDeclaration, ExportFromDeclaration,
    ExportAllDeclaration, ExportNamedDeclaration, Expression, FormalParameter, Function, ImportDeclaration,
    ImportDeclarationSpecifier, ImportOrExportKind, JSXAttributeItem, JSXAttributeName, JSXAttributeValue, JSXChild,
    JSXElement, JSXElementName, JSXExpression, JSXFragment, MethodDefinitionKind, MethodDefinitionType, ModuleExportName,
    ObjectExpression, PropertyDefinitionType, Statement, TSAsExpression, TSEnumDeclaration, TSEnumMemberName,
    TSNonNullExpression, TSSatisfiesExpression, TSTypeAnnotation, TSTypeAssertion, TSTypeParameterDeclaration,
    TSTypeParameterInstantiation, VariableDeclarator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::scope::ScopeFlags;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Loader {
    Ts,
    Tsx,
    Jsx,
    Js,
}

pub(crate) fn loader_for(path: &Path) -> Loader {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    for (suffix, loader) in [
        (".ts", Loader::Ts),
        (".tsx", Loader::Tsx),
        (".jsx", Loader::Jsx),
        (".js", Loader::Js),
        (".mjs", Loader::Js),
        (".cjs", Loader::Js),
        (".mts", Loader::Ts),
        (".cts", Loader::Ts),
    ] {
        if name.ends_with(suffix) {
            return loader;
        }
    }
    Loader::Js
}

pub(crate) fn compile(path: &Path, source: &str) -> Result<String, String> {
    let loader = loader_for(path);
    if loader == Loader::Js {
        return Ok(source.to_string());
    }
    let source_type = match loader {
        Loader::Ts => SourceType::ts(),
        Loader::Tsx => SourceType::tsx(),
        Loader::Jsx => SourceType::jsx(),
        Loader::Js => SourceType::mjs(),
    }
    .with_module(true);
    let stripped = strip(source, source_type).map_err(|(message, at)| bun_error(source, &message, at))?;
    reprint(&stripped).map_err(|(message, at)| bun_error(&stripped, &message, at))
}

pub(crate) fn js_parse_error(source: &str) -> Option<String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs()).parse();
    let diagnostic = (&parsed.diagnostics).into_iter().next()?;
    let at = diagnostic.labels.iter().next().map_or(source.len(), |label| label.offset() as usize);
    let at = if at >= trimmed_end(source) { source.len() } else { at };
    let (line, column) = line_column(source, at);
    Some(format!("{} ({line}:{column})", acorn_message(&diagnostic.message, source, at)))
}

fn acorn_message(message: &str, source: &str, at: usize) -> String {
    if message.starts_with("Unterminated string") {
        return "Unterminated string constant".to_string();
    }
    if message.starts_with("Unterminated template") {
        return "Unterminated template".to_string();
    }
    if message.starts_with("Unterminated regular expression") {
        return "Unterminated regular expression".to_string();
    }
    if at >= source.len() || message.starts_with("Unexpected token") || message.starts_with("Expected") {
        return "Unexpected token".to_string();
    }
    message.to_string()
}

fn trimmed_end(text: &str) -> usize {
    text.trim_end().len()
}

fn line_column(text: &str, at: usize) -> (usize, usize) {
    let at = at.min(text.len());
    let before = &text[..floor_boundary(text, at)];
    let line = before.matches('\n').count() + 1;
    let start = before.rfind('\n').map_or(0, |index| index + 1);
    (line, before[start..].encode_utf16().count())
}

fn floor_boundary(text: &str, mut at: usize) -> usize {
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn bun_error(source: &str, message: &str, at: usize) -> String {
    let eof = at >= trimmed_end(source);
    let (line, column) = if eof {
        let open = source.strip_suffix('\n').unwrap_or(source);
        let start = open.rfind('\n').map_or(0, |index| index + 1);
        (open.matches('\n').count() + 1, source[start..].encode_utf16().count())
    } else {
        line_column(source, at)
    };
    let text = if eof {
        "Unexpected end of file".to_string()
    } else if message.starts_with("Unexpected token") {
        let token: String = source[floor_boundary(source, at)..].chars().take_while(|c| !c.is_whitespace()).take(1).collect();
        format!("Unexpected {}", serde_json::to_string(&token).unwrap_or_default())
    } else {
        message.replace('`', "\"")
    };
    format!("{text} (line {line}, column {column})")
}

struct Edit {
    start: u32,
    end: u32,
    text: String,
}

#[derive(Clone)]
enum Tag {
    Name(String),
    Expr(u32, u32),
    Fragment,
}

enum AttrValue {
    True,
    Str(String),
    Expr(u32, u32),
}

enum Attr {
    Prop(String, AttrValue),
    Spread(u32, u32),
}

enum Child {
    Text(String),
    Expr(u32, u32),
    Spread(u32, u32),
}

struct Jsx {
    start: u32,
    end: u32,
    tag: Tag,
    attrs: Vec<Attr>,
    children: Vec<Child>,
}

enum Item {
    Edit(Edit),
    Jsx(Jsx),
}

impl Item {
    fn range(&self) -> (u32, u32) {
        match self {
            Item::Edit(edit) => (edit.start, edit.end),
            Item::Jsx(jsx) => (jsx.start, jsx.end),
        }
    }
}

struct Stripper<'s> {
    source: &'s str,
    items: Vec<Item>,
    value_imports: HashSet<String>,
    error: Option<(String, usize)>,
}

const MODIFIERS: [&str; 7] = ["public", "private", "protected", "readonly", "override", "declare", "abstract"];

impl<'s> Stripper<'s> {
    fn remove(&mut self, start: u32, end: u32) {
        if start < end {
            self.items.push(Item::Edit(Edit { start, end, text: String::new() }));
        }
    }

    fn replace(&mut self, start: u32, end: u32, text: String) {
        self.items.push(Item::Edit(Edit { start, end, text }));
    }

    fn slice(&self, start: u32, end: u32) -> &'s str {
        &self.source[start as usize..end as usize]
    }

    fn skip_space(&self, from: u32) -> u32 {
        let rest = &self.source[from as usize..];
        from + (rest.len() - rest.trim_start().len()) as u32
    }

    fn remove_annotation(&mut self, span: Span) {
        let mut start = span.start;
        if self.source.as_bytes().get(start as usize) != Some(&b':') {
            let before = self.source[..start as usize].trim_end();
            if before.ends_with(':') {
                start = (before.len() - 1) as u32;
            }
        }
        self.remove(start, span.end);
    }

    fn remove_marker(&mut self, from: u32, marker: u8) {
        let at = self.skip_space(from);
        if self.source.as_bytes().get(at as usize) == Some(&marker) {
            self.remove(at, at + 1);
        }
    }

    fn remove_modifiers(&mut self, start: u32) {
        let mut at = start;
        loop {
            let rest = &self.source[at as usize..];
            let word: String = rest.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
            if word.is_empty() {
                return;
            }
            let after = at + word.len() as u32;
            let next = self.source[after as usize..].chars().next();
            let followed = next.is_some_and(|c| c.is_whitespace());
            if MODIFIERS.contains(&word.as_str()) && followed {
                let skip = self.skip_space(after);
                self.remove(at, skip);
                at = skip;
            } else if (word == "static" || word == "async" || word == "accessor") && followed {
                at = self.skip_space(after);
            } else {
                return;
            }
        }
    }

    fn statement_is_types_only(declaration: &Declaration<'_>) -> bool {
        match declaration {
            Declaration::TSTypeAliasDeclaration(_)
            | Declaration::TSInterfaceDeclaration(_)
            | Declaration::TSGlobalDeclaration(_) => true,
            Declaration::TSExternalModuleDeclaration(module) => module.declare || module.body.is_none(),
            Declaration::TSNamespaceDeclaration(namespace) => namespace.declare,
            Declaration::TSEnumDeclaration(enumeration) => enumeration.declare,
            Declaration::VariableDeclaration(variables) => variables.declare,
            Declaration::FunctionDeclaration(function) => function.declare || function.body.is_none(),
            Declaration::ClassDeclaration(class) => class.declare,
            Declaration::TSImportEqualsDeclaration(import) => import.import_kind == ImportOrExportKind::Type,
        }
    }

    fn enum_text(&self, it: &TSEnumDeclaration<'_>) -> String {
        let name = self.slice(it.id.span.start, it.id.span.end).to_string();
        let mut body = String::new();
        let mut next: Option<f64> = Some(0.0);
        for member in &it.body.members {
            let key = match &member.id {
                TSEnumMemberName::Identifier(identifier) => self.slice(identifier.span.start, identifier.span.end).to_string(),
                TSEnumMemberName::String(literal) | TSEnumMemberName::ComputedString(literal) => {
                    literal.value.as_str().unwrap_or_default().to_string()
                }
                TSEnumMemberName::ComputedTemplateString(template) => {
                    let raw = self.slice(template.span.start, template.span.end);
                    raw.trim_matches('`').to_string()
                }
            };
            let key_json = serde_json::to_string(&key).unwrap_or_default();
            match &member.initializer {
                Some(Expression::StringLiteral(literal)) => {
                    let text = self.slice(literal.span.start, literal.span.end);
                    body.push_str(&format!("{name}[{key_json}] = {text};\n"));
                    next = None;
                }
                Some(Expression::NumericLiteral(number)) => {
                    let text = self.slice(number.span.start, number.span.end);
                    body.push_str(&format!("{name}[{name}[{key_json}] = {text}] = {key_json};\n"));
                    next = Some(number.value + 1.0);
                }
                Some(other) => {
                    let span = other.span();
                    let text = self.slice(span.start, span.end);
                    body.push_str(&format!("{name}[{name}[{key_json}] = {text}] = {key_json};\n"));
                    next = None;
                }
                None => {
                    let value = next.unwrap_or(f64::NAN);
                    let text = if value.fract() == 0.0 && value.is_finite() { format!("{}", value as i64) } else { "NaN".to_string() };
                    body.push_str(&format!("{name}[{name}[{key_json}] = {text}] = {key_json};\n"));
                    next = next.map(|value| value + 1.0);
                }
            }
        }
        format!("var {name};\n(({name}) => {{\n{body}}})({name} || ({name} = {{}}));")
    }

    fn import_text(&self, it: &ImportDeclaration<'_>, kept: &[&ImportDeclarationSpecifier<'_>]) -> String {
        let mut default = None;
        let mut namespace = None;
        let mut named = Vec::new();
        for specifier in kept {
            match specifier {
                ImportDeclarationSpecifier::ImportDefaultSpecifier(default_specifier) => {
                    default = Some(self.slice(default_specifier.local.span.start, default_specifier.local.span.end));
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(namespace_specifier) => {
                    namespace = Some(self.slice(namespace_specifier.local.span.start, namespace_specifier.local.span.end));
                }
                ImportDeclarationSpecifier::ImportSpecifier(named_specifier) => {
                    let text = self.slice(named_specifier.span.start, named_specifier.span.end);
                    named.push(text.strip_prefix("type ").unwrap_or(text).trim().to_string());
                }
            }
        }
        let mut clauses = Vec::new();
        if let Some(default) = default {
            clauses.push(default.to_string());
        }
        if let Some(namespace) = namespace {
            clauses.push(format!("* as {namespace}"));
        }
        if !named.is_empty() {
            clauses.push(format!("{{ {} }}", named.join(", ")));
        }
        let source = self.slice(it.source.span.start, it.source.span.end);
        format!("import {} from {source};", clauses.join(", "))
    }

    fn jsx_tag(&self, name: &JSXElementName<'_>) -> Tag {
        let span = name.span();
        let text = self.slice(span.start, span.end);
        match name {
            JSXElementName::Identifier(_) => Tag::Name(text.to_string()),
            JSXElementName::NamespacedName(_) => Tag::Name(text.to_string()),
            JSXElementName::IdentifierReference(_)
            | JSXElementName::MemberExpression(_)
            | JSXElementName::ThisExpression(_) => Tag::Expr(span.start, span.end),
        }
    }

    fn jsx_children(&self, children: &[JSXChild<'_>]) -> Vec<Child> {
        let mut out = Vec::new();
        for child in children {
            match child {
                JSXChild::Text(text) => {
                    let cleaned = clean_jsx_text(self.slice(text.span.start, text.span.end));
                    if !cleaned.is_empty() {
                        out.push(Child::Text(decode_entities(&cleaned)));
                    }
                }
                JSXChild::Element(element) => out.push(Child::Expr(element.span.start, element.span.end)),
                JSXChild::Fragment(fragment) => out.push(Child::Expr(fragment.span.start, fragment.span.end)),
                JSXChild::ExpressionContainer(container) => {
                    if let JSXExpression::EmptyExpression(_) = &container.expression {
                        continue;
                    }
                    let span = container.expression.span();
                    out.push(Child::Expr(span.start, span.end));
                }
                JSXChild::Spread(spread) => {
                    let span = spread.expression.span();
                    out.push(Child::Spread(span.start, span.end));
                }
            }
        }
        out
    }
}

impl<'a> Visit<'a> for Stripper<'_> {
    fn visit_ts_type_annotation(&mut self, it: &TSTypeAnnotation<'a>) {
        self.remove_annotation(it.span);
    }

    fn visit_ts_type_parameter_declaration(&mut self, it: &TSTypeParameterDeclaration<'a>) {
        self.remove(it.span.start, it.span.end);
    }

    fn visit_ts_type_parameter_instantiation(&mut self, it: &TSTypeParameterInstantiation<'a>) {
        self.remove(it.span.start, it.span.end);
    }

    fn visit_ts_as_expression(&mut self, it: &TSAsExpression<'a>) {
        self.remove(it.expression.span().end, it.span.end);
        self.visit_expression(&it.expression);
    }

    fn visit_ts_satisfies_expression(&mut self, it: &TSSatisfiesExpression<'a>) {
        self.remove(it.expression.span().end, it.span.end);
        self.visit_expression(&it.expression);
    }

    fn visit_ts_non_null_expression(&mut self, it: &TSNonNullExpression<'a>) {
        if self.source.as_bytes().get(it.span.end as usize - 1) == Some(&b'!') {
            self.remove(it.span.end - 1, it.span.end);
        }
        self.visit_expression(&it.expression);
    }

    fn visit_ts_type_assertion(&mut self, it: &TSTypeAssertion<'a>) {
        self.remove(it.span.start, it.expression.span().start);
        self.visit_expression(&it.expression);
    }

    fn visit_declaration(&mut self, it: &Declaration<'a>) {
        if Self::statement_is_types_only(it) {
            let span = it.span();
            self.remove(span.start, span.end);
            return;
        }
        if let Declaration::TSEnumDeclaration(enumeration) = it {
            let text = self.enum_text(enumeration);
            self.replace(enumeration.span.start, enumeration.span.end, text);
            return;
        }
        if let Declaration::TSNamespaceDeclaration(namespace) = it {
            self.error.get_or_insert(("a namespace is not supported in a hooks module".to_string(), namespace.span.start as usize));
            return;
        }
        walk::walk_declaration(self, it);
    }

    fn visit_export_declaration(&mut self, it: &ExportDeclaration<'a>) {
        if Self::statement_is_types_only(&it.declaration) {
            self.remove(it.span.start, it.span.end);
            return;
        }
        walk::walk_export_declaration(self, it);
    }

    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        if it.export_kind == ImportOrExportKind::Type {
            self.remove(it.span.start, it.span.end);
            return;
        }
        let typed: Vec<_> = it.specifiers.iter().filter(|specifier| specifier.export_kind == ImportOrExportKind::Type).collect();
        if !typed.is_empty() {
            let kept: Vec<String> = it
                .specifiers
                .iter()
                .filter(|specifier| specifier.export_kind != ImportOrExportKind::Type)
                .map(|specifier| self.slice(specifier.span.start, specifier.span.end).to_string())
                .collect();
            let text = if kept.is_empty() { String::new() } else { format!("export {{ {} }};", kept.join(", ")) };
            self.replace(it.span.start, it.span.end, text);
            return;
        }
        walk::walk_export_named_declaration(self, it);
    }

    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        if it.export_kind == ImportOrExportKind::Type {
            self.remove(it.span.start, it.span.end);
            return;
        }
        let kept: Vec<String> = it
            .specifiers
            .iter()
            .filter(|specifier| specifier.export_kind != ImportOrExportKind::Type)
            .map(|specifier| self.slice(specifier.span.start, specifier.span.end).to_string())
            .collect();
        let source = self.slice(it.source.span.start, it.source.span.end);
        if kept.len() != it.specifiers.len() || it.with_clause.is_some() {
            let text = if kept.is_empty() { String::new() } else { format!("export {{ {} }} from {source};", kept.join(", ")) };
            self.replace(it.span.start, it.span.end, text);
        }
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        if let Some(with_clause) = &it.with_clause {
            let start = self.source[..with_clause.span.start as usize].trim_end().len() as u32;
            self.remove(start, with_clause.span.end);
        }
    }

    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        if it.import_kind == ImportOrExportKind::Type {
            self.remove(it.span.start, it.span.end);
            return;
        }
        let Some(specifiers) = &it.specifiers else {
            if let Some(with_clause) = &it.with_clause {
                let start = self.source[..with_clause.span.start as usize].trim_end().len() as u32;
                self.remove(start, with_clause.span.end);
            }
            return;
        };
        let kept: Vec<&ImportDeclarationSpecifier<'_>> = specifiers
            .iter()
            .filter(|specifier| {
                let typed = matches!(specifier, ImportDeclarationSpecifier::ImportSpecifier(named) if named.import_kind == ImportOrExportKind::Type);
                let local = specifier.local();
                !typed && self.value_imports.contains(self.slice(local.span.start, local.span.end))
            })
            .collect();
        if kept.is_empty() {
            if !specifiers.is_empty() {
                self.remove(it.span.start, it.span.end);
            }
            return;
        }
        if kept.len() != specifiers.len() || it.with_clause.is_some() {
            let text = self.import_text(it, &kept);
            self.replace(it.span.start, it.span.end, text);
        }
    }

    fn visit_formal_parameter(&mut self, it: &FormalParameter<'a>) {
        if it.accessibility.is_some() || it.readonly || it.r#override {
            self.remove_modifiers(it.span.start);
        }
        if it.optional {
            self.remove_marker(it.pattern.span().end, b'?');
        }
        walk::walk_formal_parameter(self, it);
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if it.definite {
            self.remove_marker(it.id.span().end, b'!');
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        if let Some(this_param) = &it.this_param {
            let after = self.skip_space(this_param.span.end);
            let end = if self.source.as_bytes().get(after as usize) == Some(&b',') { self.skip_space(after + 1) } else { this_param.span.end };
            self.remove(this_param.span.start, end);
        }
        walk::walk_function(self, it, flags);
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        walk::walk_arrow_function_expression(self, it);
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        if it.r#abstract {
            self.remove_modifiers(it.span.start);
        }
        if let (Some(first), Some(last)) = (it.implements.first(), it.implements.last()) {
            let before = &self.source[..first.span.start as usize];
            if let Some(keyword) = before.rfind("implements") {
                let start = self.source[..keyword].trim_end().len() as u32;
                self.remove(start, last.span.end);
            }
        }
        // Parameter properties become assignments in the constructor.
        for element in &it.body.body {
            if let ClassElement::MethodDefinition(method) = element {
                if method.kind != MethodDefinitionKind::Constructor {
                    continue;
                }
                let names: Vec<String> = method
                    .value
                    .params
                    .items
                    .iter()
                    .filter(|parameter| parameter.accessibility.is_some() || parameter.readonly || parameter.r#override)
                    .filter_map(|parameter| match &parameter.pattern {
                        BindingPattern::BindingIdentifier(identifier) => Some(self.slice(identifier.span.start, identifier.span.end).to_string()),
                        _ => None,
                    })
                    .collect();
                let Some(body) = &method.value.body else { continue };
                if names.is_empty() {
                    continue;
                }
                let at = body
                    .statements
                    .first()
                    .filter(|statement| {
                        matches!(statement, Statement::ExpressionStatement(expression)
                            if matches!(&expression.expression, Expression::CallExpression(call) if matches!(call.callee, Expression::Super(_))))
                    })
                    .map_or(body.span.start + 1, |statement| statement.span().end);
                let text: String = names.iter().map(|name| format!(" this.{name} = {name};")).collect();
                self.items.push(Item::Edit(Edit { start: at, end: at, text }));
            }
        }
        walk::walk_class(self, it);
    }

    fn visit_class_element(&mut self, it: &ClassElement<'a>) {
        match it {
            ClassElement::TSIndexSignature(signature) => {
                self.remove(signature.span.start, signature.span.end);
                return;
            }
            ClassElement::PropertyDefinition(property) => {
                if property.declare || property.r#type == PropertyDefinitionType::TSAbstractPropertyDefinition {
                    self.remove(property.span.start, property.span.end);
                    return;
                }
                self.remove_modifiers(property.span.start);
                if property.optional {
                    self.remove_marker(property.key.span().end, b'?');
                }
                if property.definite {
                    self.remove_marker(property.key.span().end, b'!');
                }
            }
            ClassElement::MethodDefinition(method) => {
                if method.r#type == MethodDefinitionType::TSAbstractMethodDefinition || method.value.body.is_none() {
                    self.remove(method.span.start, method.span.end);
                    return;
                }
                self.remove_modifiers(method.span.start);
                if method.optional {
                    self.remove_marker(method.key.span().end, b'?');
                }
            }
            ClassElement::AccessorProperty(accessor) => {
                self.remove_modifiers(accessor.span.start);
            }
            ClassElement::StaticBlock(_) => {}
        }
        walk::walk_class_element(self, it);
    }

    fn visit_jsx_element(&mut self, it: &JSXElement<'a>) {
        let opening = &it.opening_element;
        let mut attrs = Vec::new();
        for item in &opening.attributes {
            match item {
                JSXAttributeItem::Attribute(attribute) => {
                    let name_span = match &attribute.name {
                        JSXAttributeName::Identifier(identifier) => identifier.span,
                        JSXAttributeName::NamespacedName(namespaced) => namespaced.span,
                    };
                    let key = self.slice(name_span.start, name_span.end).to_string();
                    let value = match &attribute.value {
                        None => AttrValue::True,
                        Some(JSXAttributeValue::StringLiteral(literal)) => {
                            let raw = self.slice(literal.span.start + 1, literal.span.end.saturating_sub(1).max(literal.span.start + 1));
                            AttrValue::Str(decode_entities(raw))
                        }
                        Some(JSXAttributeValue::ExpressionContainer(container)) => match &container.expression {
                            JSXExpression::EmptyExpression(_) => AttrValue::True,
                            expression => {
                                let span = expression.span();
                                AttrValue::Expr(span.start, span.end)
                            }
                        },
                        Some(JSXAttributeValue::Element(element)) => AttrValue::Expr(element.span.start, element.span.end),
                        Some(JSXAttributeValue::Fragment(fragment)) => AttrValue::Expr(fragment.span.start, fragment.span.end),
                    };
                    attrs.push(Attr::Prop(key, value));
                }
                JSXAttributeItem::SpreadAttribute(spread) => {
                    let span = spread.argument.span();
                    attrs.push(Attr::Spread(span.start, span.end));
                }
            }
        }
        let jsx = Jsx {
            start: it.span.start,
            end: it.span.end,
            tag: self.jsx_tag(&opening.name),
            attrs,
            children: self.jsx_children(&it.children),
        };
        self.items.push(Item::Jsx(jsx));
        walk::walk_jsx_element(self, it);
    }

    fn visit_jsx_fragment(&mut self, it: &JSXFragment<'a>) {
        let jsx = Jsx { start: it.span.start, end: it.span.end, tag: Tag::Fragment, attrs: Vec::new(), children: self.jsx_children(&it.children) };
        self.items.push(Item::Jsx(jsx));
        walk::walk_jsx_fragment(self, it);
    }
}

fn clean_jsx_text(raw: &str) -> String {
    let lines: Vec<&str> = raw.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect();
    let last_non_empty = lines.iter().rposition(|line| !line.trim().is_empty());
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        let mut text = line.replace('\t', " ");
        if index != 0 {
            text = text.trim_start().to_string();
        }
        if index != lines.len() - 1 {
            text = text.trim_end().to_string();
        }
        if text.is_empty() {
            continue;
        }
        if Some(index) != last_non_empty {
            text.push(' ');
        }
        out.push_str(&text);
    }
    out
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32),
            _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(character) => {
                out.push(character);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c == '$' || c == '_' || c.is_alphabetic()) && chars.all(|c| c == '$' || c == '_' || c.is_alphanumeric())
}

struct Renderer<'r> {
    source: &'r str,
    items: Vec<Item>,
}

impl Renderer<'_> {
    fn render(&self, start: u32, end: u32) -> String {
        let mut out = String::new();
        let mut cursor = start;
        let first = self.items.partition_point(|item| item.range().0 < start);
        for item in &self.items[first..] {
            let (item_start, item_end) = item.range();
            if item_start >= end {
                break;
            }
            if item_start < cursor || item_end > end {
                continue;
            }
            out.push_str(&self.source[cursor as usize..item_start as usize]);
            match item {
                Item::Edit(edit) => out.push_str(&edit.text),
                Item::Jsx(jsx) => out.push_str(&self.lower(jsx)),
            }
            cursor = item_end;
        }
        out.push_str(&self.source[cursor as usize..end as usize]);
        out
    }

    fn lower(&self, jsx: &Jsx) -> String {
        let tag = match &jsx.tag {
            Tag::Fragment => "Fragment".to_string(),
            Tag::Name(name) if name.contains(':') || name.chars().next().is_some_and(|c| c.is_ascii_lowercase()) || name.contains('-') => {
                serde_json::to_string(name).unwrap_or_default()
            }
            Tag::Name(name) => name.clone(),
            Tag::Expr(start, end) => self.render(*start, *end),
        };
        let props = if jsx.attrs.is_empty() {
            "null".to_string()
        } else {
            let parts: Vec<String> = jsx
                .attrs
                .iter()
                .map(|attr| match attr {
                    Attr::Prop(key, value) => {
                        let key = if is_identifier(key) { key.clone() } else { serde_json::to_string(key).unwrap_or_default() };
                        let value = match value {
                            AttrValue::True => "true".to_string(),
                            AttrValue::Str(text) => serde_json::to_string(text).unwrap_or_default(),
                            AttrValue::Expr(start, end) => self.render(*start, *end),
                        };
                        format!("{key}: {value}")
                    }
                    Attr::Spread(start, end) => format!("...{}", self.render(*start, *end)),
                })
                .collect();
            format!("{{ {} }}", parts.join(", "))
        };
        let mut arguments = vec![tag, props];
        for child in &jsx.children {
            arguments.push(match child {
                Child::Text(text) => serde_json::to_string(text).unwrap_or_default(),
                Child::Expr(start, end) => self.render(*start, *end),
                Child::Spread(start, end) => format!("...{}", self.render(*start, *end)),
            });
        }
        format!("h({})", arguments.join(", "))
    }
}

fn value_imports(program: &oxc_ast::ast::Program<'_>) -> HashSet<String> {
    let semantic = oxc_semantic::SemanticBuilder::new().build(program).semantic;
    let scoping = semantic.scoping();
    let mut out = HashSet::new();
    for statement in &program.body {
        let Statement::ImportDeclaration(import) = statement else { continue };
        let Some(specifiers) = &import.specifiers else { continue };
        for specifier in specifiers {
            let local = specifier.local();
            let Some(symbol) = local.symbol_id.get() else { continue };
            if scoping.get_resolved_references(symbol).any(|reference| reference.is_value()) {
                out.insert(local.name.to_string());
            }
        }
    }
    out
}

fn strip(source: &str, source_type: SourceType) -> Result<String, (String, usize)> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if let Some(diagnostic) = (&parsed.diagnostics).into_iter().next() {
        let at = diagnostic.labels.iter().next().map_or(source.len(), |label| label.offset() as usize);
        return Err((diagnostic.message.to_string(), at));
    }
    let mut stripper = Stripper { source, items: Vec::new(), value_imports: value_imports(&parsed.program), error: None };
    stripper.visit_program(&parsed.program);
    if let Some(error) = stripper.error.take() {
        return Err(error);
    }
    let mut items = stripper.items;
    items.sort_by(|left, right| {
        let (left_start, left_end) = left.range();
        let (right_start, right_end) = right.range();
        left_start.cmp(&right_start).then(right_end.cmp(&left_end))
    });
    let renderer = Renderer { source, items };
    Ok(renderer.render(0, source.len() as u32))
}

struct Objects<'t> {
    text: &'t str,
    spans: Vec<(u32, u32, bool)>,
}

impl<'a> Visit<'a> for Objects<'_> {
    fn visit_object_expression(&mut self, it: &ObjectExpression<'a>) {
        let multi = self.text[it.span.start as usize..it.span.end as usize].contains('\n');
        self.spans.push((it.span.start, it.span.end, multi));
        walk::walk_object_expression(self, it);
    }
}

fn objects(text: &str, program: &oxc_ast::ast::Program<'_>) -> Vec<(u32, u32, bool)> {
    let mut walker = Objects { text, spans: Vec::new() };
    walker.visit_program(program);
    walker.spans
}

fn reprint(text: &str) -> Result<String, (String, usize)> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, SourceType::mjs()).parse();
    if let Some(diagnostic) = (&parsed.diagnostics).into_iter().next() {
        let at = diagnostic.labels.iter().next().map_or(text.len(), |label| label.offset() as usize);
        return Err((diagnostic.message.to_string(), at));
    }
    let written = objects(text, &parsed.program);
    let options = oxc_codegen::CodegenOptions { comments: oxc_codegen::CommentOptions::disabled(), ..Default::default() };
    let printed = oxc_codegen::Codegen::new().with_options(options).build(&parsed.program).code;
    let reread_allocator = Allocator::default();
    let reread = Parser::new(&reread_allocator, &printed, SourceType::mjs()).parse();
    if !reread.diagnostics.is_empty() {
        return Ok(printed);
    }
    let printed_objects = objects(&printed, &reread.program);
    if printed_objects.len() != written.len() {
        return Ok(printed);
    }
    // An object written on one line stays on one line: the printer breaks
    // every object of two or more properties.
    let mut collapse: Vec<(u32, u32)> = written
        .iter()
        .zip(&printed_objects)
        .filter(|((_, _, was_multi), (_, _, is_multi))| !was_multi && *is_multi)
        .map(|(_, (start, end, _))| (*start, *end))
        .collect();
    collapse.sort_by(|left, right| left.0.cmp(&right.0).then(right.1.cmp(&left.1)));
    let mut out = String::with_capacity(printed.len());
    let mut cursor = 0usize;
    for (start, end) in collapse {
        let (start, end) = (start as usize, end as usize);
        if start < cursor {
            continue;
        }
        out.push_str(&printed[cursor..start]);
        out.push_str(&join_lines(&printed[start..end]));
        cursor = end;
    }
    out.push_str(&printed[cursor..]);
    Ok(out)
}

fn join_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut lines = text.split('\n');
    if let Some(first) = lines.next() {
        out.push_str(first.trim_end());
    }
    for line in lines {
        out.push(' ');
        out.push_str(line.trim());
    }
    out
}

pub(crate) const CLAUDE_CODE_MODULE: &str = "export {};\n";

#[allow(dead_code)]
fn export_name(name: &ModuleExportName<'_>) -> String {
    match name {
        ModuleExportName::IdentifierName(identifier) => identifier.name.to_string(),
        ModuleExportName::IdentifierReference(identifier) => identifier.name.to_string(),
        ModuleExportName::StringLiteral(literal) => literal.value.as_str().unwrap_or_default().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ts(source: &str) -> String {
        compile(&PathBuf::from("/p/hooks/register.ts"), source).unwrap()
    }

    #[test]
    fn types_go_and_lines_follow_the_printer() {
        let out = ts("export const register = (on: any) => {\n  on('no.such.event', () => {})\n}\n");
        assert_eq!(out.lines().nth(1).map(str::trim), Some("on(\"no.such.event\", () => {});"));
    }

    #[test]
    fn single_line_objects_stay_single_line() {
        let out = ts("export const r = (on: any) => {\n  on('a', ($: any, e: any, next: any) => next({ ...e, text: 'x' }))\n}\n");
        assert!(out.contains("next({ ...e, text: \"x\" })"), "{out}");
    }

    #[test]
    fn type_only_imports_are_elided() {
        let out = ts("import type { Register } from 'claude-code'\nimport { Other } from 'claude-code'\nconst x: Other | null = null\nexport const register: Register = () => {}\n");
        assert!(!out.contains("import"), "{out}");
    }

    #[test]
    fn jsx_lowers_to_h() {
        let out = compile(&PathBuf::from("/p/a.tsx"), "export const v = <Box a=\"1\" b={2}>hi {x}</Box>\n").unwrap();
        assert!(out.contains("h(Box, { a: \"1\", b: 2 }, \"hi \", x)"), "{out}");
    }

    #[test]
    fn eof_reads_as_the_transpiler_words_it() {
        let error = compile(&PathBuf::from("/p/a.ts"), "export const register = (on: any) => {\n").unwrap_err();
        assert_eq!(error, "Unexpected end of file (line 1, column 39)");
    }
}
