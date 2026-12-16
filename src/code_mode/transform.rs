use std::collections::{HashMap, HashSet};

use super::print;
use super::precheck::TransformMeta;
use oxc_ast::ast::BindingPattern;
use oxc_ast::ast::{ArrowFunctionBody, AssignmentTarget, AssignmentTargetMaybeDefault, AssignmentTargetProperty, Expression, Statement, VariableDeclarationKind};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use super::precheck::{Lexical, StatementFacts};
use oxc_span::{GetSpan, Span as OxcSpan};

use super::precheck::Span;

#[path = "transform/diagnostics.rs"]
mod diagnostics;
#[path = "transform/scan.rs"]
mod scan;

fn bound_names(pattern: &BindingPattern<'_>, names: &mut Vec<String>) {
    match pattern {
        BindingPattern::BindingIdentifier(identifier) => names.push(identifier.name.to_string()),
        BindingPattern::AssignmentPattern(pattern) => bound_names(&pattern.left, names),
        BindingPattern::ObjectPattern(pattern) => {
            for property in &pattern.properties {
                bound_names(&property.value, names);
            }
            if let Some(rest) = &pattern.rest {
                bound_names(&rest.argument, names);
            }
        }
        BindingPattern::ArrayPattern(pattern) => {
            for element in pattern.elements.iter().flatten() {
                bound_names(element, names);
            }
            if let Some(rest) = &pattern.rest {
                bound_names(&rest.argument, names);
            }
        }
    }
}

fn source_span(span: OxcSpan, offset: usize) -> Span {
    Span { start: span.start as usize - offset, end: span.end as usize - offset }
}

fn source_slice(source: &str, span: OxcSpan) -> &str {
    &source[span.start as usize..span.end as usize]
}

struct Rewritten {
    text: String,
    edit_positions: Vec<(usize, usize)>,
}

fn rewritten_slice(source: &str, span: OxcSpan, edits: &[super::transform_nested::Edit]) -> Rewritten {
    let start = span.start as usize;
    let end = span.end as usize;
    let mut text = String::new();
    let mut edit_positions = Vec::new();
    let mut at = start;
    for (index, edit) in edits.iter().enumerate().filter(|(_, edit)| edit.start >= start && edit.end <= end) {
        text.push_str(&source[at..edit.start]);
        edit_positions.push((index, text.len()));
        text.push_str(&edit.text);
        at = edit.end;
    }
    text.push_str(&source[at..end]);
    Rewritten { text, edit_positions }
}

fn shifted_edits(edits: Vec<(usize, usize)>, shift: usize) -> Vec<(usize, usize)> {
    edits.into_iter().map(|(index, offset)| (index, offset + shift)).collect()
}

fn assignment_target_names(target: &AssignmentTarget<'_>, names: &mut Vec<String>) {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(identifier) => names.push(identifier.name.to_string()),
        AssignmentTarget::ArrayAssignmentTarget(array) => {
            for element in array.elements.iter().flatten() {
                assignment_maybe_names(element, names);
            }
            if let Some(rest) = &array.rest {
                assignment_target_names(&rest.target, names);
            }
        }
        AssignmentTarget::ObjectAssignmentTarget(object) => {
            for property in &object.properties {
                match property {
                    AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(property) =>
                        names.push(property.binding.name.to_string()),
                    AssignmentTargetProperty::AssignmentTargetPropertyProperty(property) =>
                        assignment_maybe_names(&property.binding, names),
                }
            }
            if let Some(rest) = &object.rest {
                assignment_target_names(&rest.target, names);
            }
        }
        _ => {}
    }
}

fn assignment_maybe_names(target: &AssignmentTargetMaybeDefault<'_>, names: &mut Vec<String>) {
    if let AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(default) = target {
        assignment_target_names(&default.binding, names);
    } else if let Some(target) = target.as_assignment_target() {
        assignment_target_names(target, names);
    }
}

fn expression_assignments(expression: &Expression<'_>) -> Vec<String> {
    let mut expression = expression;
    while let Expression::ParenthesizedExpression(parenthesized) = expression {
        expression = &parenthesized.expression;
    }
    let mut names = Vec::new();
    if let Expression::AssignmentExpression(assignment) = expression {
        if matches!(assignment.operator.as_str(), "=" | "||=" | "??=") {
            assignment_target_names(&assignment.left, &mut names);
        }
    }
    names
}

#[derive(Default)]
struct Unit {
    text: String,
    value: Option<(usize, usize)>,
    assigned: Vec<String>,
    lexicals: Vec<UnitLexical>,
    directive: bool,
    edit_positions: Vec<(usize, usize)>,
    copy: bool,
}

struct UnitLexical {
    target: Span,
    names: Vec<String>,
    assignment: Option<(usize, usize)>,
    is_const: bool,
}

fn remember(
    bindings: &mut Bindings,
    globals: &mut Vec<String>,
    name: String,
    kind: DeclKind,
) {
    if !globals.contains(&name) {
        globals.push(name.clone());
    }
    if matches!(kind, DeclKind::Let | DeclKind::Const | DeclKind::Class) {
        bindings.earlier_lexicals.insert(name.clone());
    }
    bindings.declarations.insert(name, kind);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeclKind {
    Var,
    Let,
    Const,
    Function,
    Class,
}

#[derive(Default, Clone, Debug)]
pub struct Bindings {
    pub earlier_lexicals: HashSet<String>,
    pub declarations: HashMap<String, DeclKind>,
    pub helpers: HashSet<String>,
}

pub struct Transformed {
    pub source: String,
    pub bindings: Bindings,
    pub meta: TransformMeta,
}

#[derive(Debug)]
pub struct TransformError {
    pub message: String,
    pub line: u32,
    pub column: u32,
}

fn static_module_specifier(expression: &Expression<'_>) -> bool {
    match expression {
        Expression::StringLiteral(_) => true,
        Expression::TemplateLiteral(template) => template.expressions.is_empty(),
        Expression::ParenthesizedExpression(expression) => static_module_specifier(&expression.expression),
        _ => false,
    }
}

fn module_loading(code: &str) -> Option<&'static str> {
    if !code.contains("import") && !code.contains("require") && !code.contains("export") && !code.contains('\\') {
        return None;
    }
    let allocator = Allocator::default();
    let options = oxc_parser::ParseOptions {
        allow_return_outside_function: true,
        ..Default::default()
    };
    let parsed = Parser::new(&allocator, code, SourceType::unambiguous())
        .with_options(options)
        .parse();
    let semantic = oxc_semantic::SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program)
        .semantic;
    for node in semantic.nodes().iter() {
        match node.kind() {
            oxc_ast::AstKind::ImportDeclaration(_)
            | oxc_ast::AstKind::ExportFromDeclaration(_)
            | oxc_ast::AstKind::ExportAllDeclaration(_) => return Some("import"),
            oxc_ast::AstKind::ImportExpression(import) if static_module_specifier(&import.source) =>
                return Some("import"),
            oxc_ast::AstKind::CallExpression(call) => {
                let Expression::Identifier(identifier) = &call.callee else { continue };
                if identifier.name != "require" || call.arguments.len() != 1 {
                    continue;
                }
                let Some(argument) = call.arguments[0].as_expression() else { continue };
                if !static_module_specifier(argument) {
                    continue;
                }
                let scope = &semantic.scoping();
                let root_shadow = identifier.reference_id.get()
                    .and_then(|id| scope.get_reference(id).symbol_id())
                    .is_some_and(|id| scope.symbol_scope_id(id) == scope.root_scope_id());
                if !root_shadow {
                    return Some("require");
                }
            }
            _ => {}
        }
    }
    None
}

const PREFIX: &str = "(async()=>{\n";

enum Outcome {
    Ok { lenient: Option<(String, usize)> },
    Unparsed { lenient: Option<(String, usize)> },
    Err(Vec<diagnostics::Diag>),
}

struct Analysis {
    errors: Vec<diagnostics::Diag>,
    visit: Vec<diagnostics::Diag>,
    lenient: Option<(String, usize)>,
    unparsed: bool,
}

fn analyze(text: &str, object: bool) -> Analysis {
    let wrapped = format!("{PREFIX}{text}\n}})");
    let allocator = Allocator::default();
    let options = oxc_parser::ParseOptions { parse_regular_expression: true, ..Default::default() };
    let parsed = Parser::new(&allocator, &wrapped, SourceType::script()).with_options(options).parse();
    let rebase = |labels: &[(usize, usize)]| -> Vec<(isize, usize)> {
        labels.iter().map(|&(offset, len)| (offset as isize - PREFIX.len() as isize, len)).collect()
    };
    let mut errors: Vec<diagnostics::Diag> = Vec::new();
    let mut lenient: Option<(String, usize)> = None;
    let facts = if parsed.program.body.is_empty() {
        scan::Scan::default()
    } else {
        scan::scan(&wrapped, &parsed.program, PREFIX.len())
    };
    let context = diagnostics::Context { text, params: &facts.params, block_functions: &facts.block_functions };
    for diagnostic in &parsed.diagnostics {
        let labels = rebase(&diagnostic.labels.iter().map(|l| (l.offset() as usize, l.len() as usize)).collect::<Vec<_>>());
        let mapped = diagnostics::parser_diagnostic(&context, &diagnostic.message, &labels);
        if mapped.is_none() && lenient.is_none() {
            let first = labels.first().map_or(0, |l| l.0.max(0) as usize);
            lenient = Some(match diagnostics::invalid_regex(text, first, &diagnostic.message) {
                Some((at, message)) => (message, at),
                None => (diagnostic.message.to_string(), first),
            });
        }
        // An interpolation left open at the end: the lexer then reports the
        // template itself as unterminated too.
        let template_end = diagnostic.message == "Unterminated string" && mapped.as_ref().is_some_and(|d| d.eof);
        errors.extend(mapped);
        if template_end {
            errors.push(diagnostics::Diag { offset: usize::MAX, message: "Unterminated string literal".to_owned(), eof: true });
        }
    }
    if object && !parsed.diagnostics.is_empty() {
        if let Some(error) = diagnostics::object_literal_error(text) {
            errors = vec![error];
        }
    }
    if parsed.program.body.is_empty() {
        let unparsed = errors.is_empty() && !parsed.diagnostics.is_empty();
        return Analysis { errors, visit: Vec::new(), lenient, unparsed };
    }
    let checked = oxc_semantic::SemanticBuilder::new()
        .with_check_syntax_error(true)
        .with_build_nodes(true)
        .build(&parsed.program);
    for diagnostic in &checked.diagnostics {
        let labels = rebase(&diagnostic.labels.iter().map(|l| (l.offset() as usize, l.len() as usize)).collect::<Vec<_>>());
        let mapped = diagnostics::semantic_diagnostic(&context, &diagnostic.message, &labels);
        let spurious = diagnostic.message.starts_with("Identifier `") && diagnostic.message.ends_with("has already been declared");
        if mapped.is_none() && lenient.is_none() && !spurious {
            let pick = if diagnostic.message.starts_with("Multiple constructor") || diagnostic.message.starts_with("Label `") { 1 } else { 0 };
            lenient = Some((diagnostic.message.to_string(), labels.get(pick).or(labels.first()).map_or(0, |l| l.0.max(0) as usize)));
        }
        errors.extend(mapped);
    }
    errors.extend(facts.sync_awaits.iter().map(|&at| diagnostics::await_outside_async(text, at)));
    errors.extend(facts.octal_escapes.iter().map(|&(at, message, _)| diagnostics::Diag { offset: at, message: message.to_owned(), eof: false }));
    errors.extend(facts.static_block_returns.iter().map(|&at| diagnostics::static_block_return(at)));
    if text.contains("<!--") || text.contains("-->") {
        errors.extend(diagnostics::legacy_html_comment(text));
    }
    let mut visit: Vec<diagnostics::Diag> = scan::const_assignments(&checked.semantic, PREFIX.len())
        .into_iter()
        .map(|(offset, name, folded)| diagnostics::const_assignment(&name, offset, folded))
        .chain(facts.duplicate_params.iter().map(|(offset, name)| diagnostics::Diag {
            offset: *offset,
            message: format!("\"{name}\" cannot be bound multiple times in the same parameter list"),
            eof: false,
        }))
        .collect();
    visit.sort_by_key(|error| error.offset);
    Analysis { errors, visit, lenient, unparsed: false }
}

fn diagnose(text: &str, object: bool) -> Outcome {
    let mut analysis = analyze(text, object);
    if analysis.errors.is_empty() && analysis.visit.is_empty() {
        return if analysis.unparsed {
            Outcome::Unparsed { lenient: analysis.lenient }
        } else {
            Outcome::Ok { lenient: analysis.lenient }
        };
    }
    if analysis.errors.is_empty() && analysis.unparsed {
        return Outcome::Unparsed { lenient: analysis.lenient };
    }
    let mut source = text.to_owned();
    let mut all: Vec<diagnostics::Diag> = Vec::new();
    let mut eof_pass: Option<usize> = None;
    for pass in 0..24 {
        let mut errors = std::mem::take(&mut analysis.errors);
        errors.sort_by_key(|error| error.key(source.len()));
        let mut patched = false;
        let analysis_eof_errors = errors.iter().filter(|error| error.eof).count();
        for error in errors {
            let fresh = if error.eof {
                !all.iter().any(|seen| seen.eof) || eof_pass == Some(pass)
            } else {
                !all.iter().any(|seen| seen.offset == error.offset && seen.eof == error.eof && seen.message == error.message)
            };
            if fresh {
                if error.eof {
                    eof_pass = Some(pass);
                }
                all.push(error.clone());
            }
            match diagnostics::recovery(&source, &error) {
                diagnostics::Recovery::Continue => {}
                diagnostics::Recovery::Patch(at, replacement) => {
                    if source.get(at..at + replacement.len()) == Some(replacement.as_str()) {
                        return Outcome::Err(all);
                    }
                    source.replace_range(at..at + replacement.len(), &replacement);
                    patched = true;
                    break;
                }
                diagnostics::Recovery::Append(text) => {
                    // A closer the template twin also reports stays unanswered.
                    if analysis_eof_errors > 1 {
                        continue;
                    }
                    source.push_str(&text);
                    patched = true;
                    break;
                }
                diagnostics::Recovery::Stop => return Outcome::Err(all),
            }
        }
        if !patched {
            break;
        }
        // What is left of an object literal is judged by the ordinary rules.
        analysis = analyze(&source, false);
    }
    all.sort_by_key(|error| (error.key(source.len()), error.message.ends_with("has already been declared")));
    if all.is_empty() {
        all = analysis.visit;
    }
    if all.is_empty() {
        return Outcome::Ok { lenient: analysis.lenient };
    }
    Outcome::Err(all)
}

fn printed(text: &str) -> String {
    let wrapped = format!("(async()=>{{\n{text}\n}})");
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &wrapped, SourceType::script()).parse();
    if !parsed.diagnostics.is_empty() {
        return text.to_owned();
    }
    let code = oxc_codegen::Codegen::new().build(&parsed.program).code;
    let lines: Vec<&str> = code.lines().collect();
    if lines.len() < 3 {
        return text.to_owned();
    }
    lines[1..lines.len() - 1]
        .iter()
        .map(|line| {
            let line = line.strip_prefix('\t').unwrap_or(line);
            let tabs = line.len() - line.trim_start_matches('\t').len();
            format!("{}{}", "  ".repeat(tabs), &line[tabs..])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn js_whitespace(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

fn select_program(code: &str) -> Result<(String, usize, Option<(String, usize)>), TransformError> {
    let object = diagnostics::object_literal_rule(code);
    let first = if object { format!("({code})") } else { code.to_owned() };
    let shift = usize::from(object);
    let first_errors = match diagnose(&first, object) {
        Outcome::Ok { lenient } => return Ok((first, shift, lenient)),
        Outcome::Unparsed { lenient } => return Ok((first, shift, lenient.or(Some((String::new(), 0))))),
        Outcome::Err(errors) => errors,
    };
    if !code.trim_start_matches(js_whitespace).starts_with('{') {
        return Err(format_errors(code, &locate_all(&first, &first_errors)));
    }
    let wrapped = format!("({code}\n)");
    let wrapped_errors = match diagnose(&wrapped, true) {
        Outcome::Ok { lenient } => return Ok((wrapped, 1, lenient)),
        Outcome::Unparsed { lenient } => return Ok((wrapped, 1, lenient.or(Some((String::new(), 0))))),
        Outcome::Err(errors) => errors,
    };
    let block = format!(";{code}");
    let block_errors = match diagnose(&block, false) {
        Outcome::Ok { lenient } => return Ok((block, 1, lenient)),
        Outcome::Unparsed { lenient } => return Ok((block, 1, lenient.or(Some((String::new(), 0))))),
        Outcome::Err(errors) => errors,
    };
    let adjust = |errors: Vec<Located>| -> Vec<Located> {
        errors
            .into_iter()
            .map(|mut at| {
                if at.line == 1 {
                    at.column = at.column.saturating_sub(1);
                    if at.line_text.starts_with(['(', ';']) {
                        at.line_text.remove(0);
                    }
                }
                at
            })
            .collect()
    };
    let a: Vec<Located> = adjust(locate_all(&wrapped, &wrapped_errors)).into_iter().filter(|a| a.line_text != ")").collect();
    let b = adjust(locate_all(&block, &block_errors));
    let keep_a = match (a.first(), b.first()) {
        (Some(a), Some(b)) => {
            let by_line = i64::from(a.line) - i64::from(b.line);
            let by_column = i64::from(a.column) - i64::from(b.column);
            (if by_line != 0 { by_line } else { by_column }) > 0
        }
        _ => false,
    };
    Err(format_errors(code, if keep_a { &a } else { &b }))
}

struct Located {
    line: u32,
    column: u32,
    line_text: String,
    message: String,
}

fn locate_all(text: &str, diags: &[diagnostics::Diag]) -> Vec<Located> {
    diags.iter().map(|diag| locate(text, diag)).collect()
}

fn locate(text: &str, diag: &diagnostics::Diag) -> Located {
    let offset = if diag.eof {
        text.char_indices().next_back().map_or(0, |(at, _)| at)
    } else {
        diag.offset.min(text.len())
    };
    let before = &text[..offset];
    let line = before.bytes().filter(|&b| b == b'\n').count() as u32 + 1;
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);
    let column = before[line_start..].chars().count() as u32 + 1;
    let line_text = text[line_start..].split('\n').next().unwrap_or("").to_owned();
    Located { line, column, line_text, message: diag.message.clone() }
}

fn format_errors(code: &str, errors: &[Located]) -> TransformError {
    const SHOWN: usize = 5;
    let mut message = String::from("The script did not run: it failed to parse, so nothing in it was executed.");
    for at in errors.iter().take(SHOWN) {
        message.push_str(&format!("\n  line {}:{}  {}", at.line, at.column, at.message));
        if !at.line_text.is_empty() {
            message.push_str("\n    ");
            message.extend(at.line_text.chars().take(200));
        }
    }
    if errors.len() > SHOWN {
        message.push_str(&format!("\n  \u{2026} and {} more", errors.len() - SHOWN));
    }
    if code.contains('`') {
        message.push_str("\nA template literal ends at the next backtick and `${` starts an interpolation, so text that contains either (RST ``code``, a shell ${VAR}, a Python f-string) is safer in a '\u{2026}' or \"\u{2026}\" string, or read from a file.");
    }
    if code.contains("'''") || code.contains("\"\"\"") {
        message.push_str("\nJavaScript has no triple-quoted strings: use a template literal, or join lines with \\n.");
    }
    let (line, column) = errors.first().map_or((0, 0), |at| (at.line, at.column));
    TransformError { message, line, column }
}

pub(crate) fn parse_failure_text(code: &str, offset: usize, message: &str) -> String {
    let at = locate(code, &diagnostics::Diag { offset, message: message.to_owned(), eof: false });
    format_errors(code, &[at]).message
}

pub fn transform(
    code: &str,
    bindings: &Bindings,
    binding_store: &str,
) -> Result<Transformed, TransformError> {
    if let Some(kind) = module_loading(code) {
        return Err(TransformError {
            message: format!("Module loading ({kind}) is not available in REPL — the vm context is sealed. Use the tool globals instead: await Read({{file_path: '...'}}), await Glob({{pattern: '...'}}), the registered shell tool, etc."),
            line: 0,
            column: 0,
        });
    }
    let (text, shift, lenient) = select_program(code)?;
    let lenient = lenient.map(|(message, at)| (message, at.saturating_sub(shift)));
    let source_offset = PREFIX.len() + shift;
    let wrapped = format!("{PREFIX}{text}\n}})");
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &wrapped, SourceType::script()).parse();
    if parsed.program.body.is_empty() {
        let source = format!("(async()=>{{\n{code}\n}})()");
        let end = source.len();
        let meta = TransformMeta {
            code: source.clone(),
            wrapper: Span { start: 1, end },
            wrapper_body: Span { start: 0, end },
            result: None,
            lexicals: Vec::new(),
            copies: Vec::new(),
            block_functions: Vec::new(),
            statements: Vec::new(),
            outer_declarations: Vec::new(),
            kept_helpers: Vec::new(),
            bare: Vec::new(),
            usable_from: HashMap::new(),
            bindings: bindings.clone(),
            store: binding_store.to_owned(),
            lenient: lenient.or(Some((String::new(), 0))),
            resets: Vec::new(),
            statement_text: Vec::new(),
        };
        return Ok(Transformed { source, bindings: bindings.clone(), meta });
    }
    let Statement::ExpressionStatement(statement) = &parsed.program.body[0] else {
        unreachable!("parser returns the synthetic arrow expression");
    };
    let Expression::ParenthesizedExpression(parenthesized) = &statement.expression else {
        unreachable!("synthetic arrow expression is parenthesized");
    };
    let Expression::ArrowFunctionExpression(arrow) = &parenthesized.expression else {
        unreachable!("synthetic expression is an arrow");
    };
    let ArrowFunctionBody::FunctionBody(body) = &arrow.body else {
        unreachable!("synthetic arrow has a block body");
    };

    let mut next = bindings.clone();
    let mut globals = Vec::new();
    let mut units = Vec::<Unit>::new();
    let mut uninitialized = Vec::<(Span, bool, Vec<String>, usize)>::new();
    let mut nested = super::transform_nested::NestedOut::default();
    for statement in &body.statements {
        super::transform_nested::collect_nested(&wrapped, statement, &mut nested);
    }
    let returns_void = nested.top_level_for_await
        || !scan::scan(&wrapped, &parsed.program, PREFIX.len()).top_level_awaits.is_empty();
    if !body.directives.is_empty() && body.directives.iter().all(|d| d.expression.value == "use strict") {
        units.push(Unit {
            value: Some((0, 12)),
            directive: true,
            text: "\"use strict\";".to_owned(),
            ..Unit::default()
        });
    } else {
        for directive in body.directives.iter().filter(|d| d.expression.value != "use strict") {
            let text = source_slice(&wrapped, directive.span).to_owned();
            let expression = directive.expression.span;
            units.push(Unit {
                value: Some((
                    expression.start as usize - directive.span.start as usize,
                    expression.end as usize - directive.span.start as usize,
                )),
                directive: true,
                text,
                ..Unit::default()
            });
        }
    }
    let directive_units = units.len();
    let mut resets: Vec<String> = Vec::new();
    let mut kept_functions: HashSet<String> = HashSet::new();
    for statement in &body.statements {
        match statement {
            Statement::VariableDeclaration(declaration) => {
                let kind = match declaration.kind {
                    VariableDeclarationKind::Var => DeclKind::Var,
                    VariableDeclarationKind::Let => DeclKind::Let,
                    VariableDeclarationKind::Const => DeclKind::Const,
                    VariableDeclarationKind::Using | VariableDeclarationKind::AwaitUsing => {
                        let rewritten = rewritten_slice(&wrapped, declaration.span, &nested.edits);
                        units.push(Unit {
                            text: rewritten.text,
                            edit_positions: rewritten.edit_positions,
                            ..Unit::default()
                        });
                        continue;
                    }
                };
                for declaration in &declaration.declarations {
                    let mut names = Vec::new();
                    bound_names(&declaration.id, &mut names);
                    for name in &names {
                        remember(&mut next, &mut globals, name.clone(), kind);
                    }
                    let target = source_span(declaration.id.span(), source_offset);
                    if let Some(initializer) = &declaration.init {
                        let target_text = rewritten_slice(&wrapped, declaration.id.span(), &nested.edits);
                        let init_text = rewritten_slice(&wrapped, initializer.span(), &nested.edits);
                        let mut edit_positions = shifted_edits(target_text.edit_positions, 1);
                        edit_positions.extend(shifted_edits(init_text.edit_positions, target_text.text.len() + 4));
                        let text = format!("({} = {});", target_text.text, init_text.text);
                        let end = text.len() - 2;
                        let mut unit = Unit {
                            text,
                            value: Some((1, end)),
                            assigned: names,
                            edit_positions,
                            ..Unit::default()
                        };
                        if kind != DeclKind::Var {
                            unit.lexicals.push(UnitLexical {
                                target,
                                names: unit.assigned.clone(),
                                assignment: Some((1, end)),
                                is_const: kind == DeclKind::Const,
                            });
                        }
                        units.push(unit);
                    } else if kind != DeclKind::Var {
                        if kind == DeclKind::Let && matches!(declaration.id, BindingPattern::BindingIdentifier(_)) {
                            resets.push(names[0].clone());
                        }
                        uninitialized.push((target, false, names, units.len() - directive_units));
                    }
                }
            }
            Statement::FunctionDeclaration(function) => {
                let name = function.id.as_ref().expect("declaration has a name").name.to_string();
                remember(&mut next, &mut globals, name.clone(), DeclKind::Function);
                if !bindings.helpers.contains(&name) {
                    units.push(Unit {
                        text: format!("this.{name} = {name};"),
                        copy: true,
                        ..Unit::default()
                    });
                }
                kept_functions.insert(name.clone());
                let rewritten = rewritten_slice(&wrapped, function.span, &nested.edits);
                units.push(Unit {
                    text: rewritten.text,
                    edit_positions: rewritten.edit_positions,
                    assigned: vec![name],
                    ..Unit::default()
                });
            }
            Statement::ClassDeclaration(class) => {
                let name = class.id.as_ref().expect("declaration has a name").name.to_string();
                remember(&mut next, &mut globals, name.clone(), DeclKind::Class);
                let rewritten = rewritten_slice(&wrapped, class.span, &nested.edits);
                let edit_positions = shifted_edits(rewritten.edit_positions, name.len() + 4);
                let text = format!("({name} = {});", rewritten.text);
                let end = text.len() - 2;
                units.push(Unit {
                    text,
                    value: Some((1, end)),
                    assigned: vec![name.clone()],
                    lexicals: vec![UnitLexical {
                        target: source_span(class.id.as_ref().expect("named").span, source_offset),
                        names: vec![name.clone()],
                        assignment: Some((1, end)),
                        is_const: false,
                    }],
                    edit_positions,
                    ..Unit::default()
                });
            }
            Statement::EmptyStatement(_) => {}
            Statement::ExpressionStatement(expression) => {
                let mut inner = &expression.expression;
                while let Expression::ParenthesizedExpression(parenthesized) = inner {
                    inner = &parenthesized.expression;
                }
                if let Expression::SequenceExpression(sequence) = inner {
                    for expression in &sequence.expressions {
                        let rewritten = rewritten_slice(&wrapped, expression.span(), &nested.edits);
                        let edit_positions = shifted_edits(rewritten.edit_positions, 1);
                        let text = format!("({});", rewritten.text);
                        units.push(Unit {
                            value: Some((1, text.len() - 2)),
                            assigned: expression_assignments(expression),
                            text,
                            edit_positions,
                            ..Unit::default()
                        });
                    }
                } else {
                    let rewritten = rewritten_slice(&wrapped, expression.expression.span(), &nested.edits);
                    let edit_positions = shifted_edits(rewritten.edit_positions, 1);
                    let text = format!("({});", rewritten.text);
                    units.push(Unit {
                        value: Some((1, text.len() - 2)),
                        text,
                        assigned: expression_assignments(&expression.expression),
                        edit_positions,
                        ..Unit::default()
                    });
                }
            }
            Statement::ReturnStatement(statement) if returns_void && statement.argument.is_none() => {
                units.push(Unit { text: "return void 0;".to_owned(), ..Unit::default() });
            }
            _ => {
                let rewritten = rewritten_slice(&wrapped, statement.span(), &nested.edits);
                units.push(Unit {
                    text: rewritten.text,
                    edit_positions: rewritten.edit_positions,
                    ..Unit::default()
                });
            }
        }
    }

    for name in &nested.globals {
        remember(&mut next, &mut globals, name.clone(), DeclKind::Var);
    }
    let reset_units = resets.len();
    units.splice(directive_units..directive_units, resets.iter().map(|name| Unit {
        text: format!("void({name}=void 0);"),
        ..Unit::default()
    }));
    let kept: Vec<String> = globals.iter().filter(|name| bindings.helpers.contains(*name)).cloned().collect();
    let kept_units = usize::from(!kept.is_empty());
    if !kept.is_empty() {
        let declarators: Vec<String> = kept
            .iter()
            .map(|name| if kept_functions.contains(name) { name.clone() } else { format!("{name} = this.{name}") })
            .collect();
        units.insert(directive_units, Unit { text: format!("var {};", declarators.join(", ")), ..Unit::default() });
    }
    for entry in &mut uninitialized {
        entry.3 += reset_units + kept_units;
    }
    let outer: Vec<String> = globals.iter().filter(|name| !kept.contains(name)).cloned().collect();
    let mut meta_code = String::new();
    if !outer.is_empty() {
        meta_code.push_str("var ");
        meta_code.push_str(&outer.join(", "));
        meta_code.push_str(";\n");
    }
    let wrapper_start = meta_code.len();
    meta_code.push_str("(async()=>{\n");
    let body_start = meta_code.len() - 2;
    let last_value = units.last().and_then(|unit| unit.value);
    let mut statement_spans = Vec::new();
    let mut statement_text = Vec::new();
    let mut facts = Vec::new();
    let mut lexicals = Vec::new();
    let mut result = None;
    let mut copies = Vec::new();
    let mut reset_spans = Vec::new();
    let mut edit_positions = vec![None; nested.edits.len()];
    for (index, unit) in units.iter().enumerate() {
        let start = meta_code.len();
        let return_value = index + 1 == units.len() && last_value.is_some();
        let prefix_len = if return_value {
            meta_code.push_str("return {__proto__:null,\nvalue:(");
            meta_code.len() - start
        } else {
            0
        };
        if return_value {
            let (a, b) = unit.value.expect("final expression");
            meta_code.push_str(&unit.text[a..b]);
            meta_code.push_str(")};\n");
        } else {
            meta_code.push_str(&unit.text);
            meta_code.push('\n');
        }
        let end = meta_code.len() - 1;
        if return_value {
            result = Some(Span { start, end });
        }
        if unit.copy {
            copies.push(Span { start, end });
        }
        if index >= directive_units && index < directive_units + kept_units + reset_units {
            reset_spans.push(Span { start, end });
        }
        for &(edit, offset) in &unit.edit_positions {
            let mapped = if return_value {
                let (a, b) = unit.value.expect("final expression");
                (a..=b).contains(&offset).then(|| start + prefix_len + offset - a)
            } else {
                Some(start + offset)
            };
            if let Some(mapped) = mapped {
                edit_positions[edit] = Some(mapped);
            }
        }
        for lexical in &unit.lexicals {
            let assignment = lexical.assignment.map(|(a, b)| {
                let adjustment = if return_value {
                    prefix_len as isize - unit.value.expect("final expression").0 as isize
                } else {
                    0
                };
                Span {
                    start: (start as isize + a as isize + adjustment) as usize,
                    end: (start as isize + b as isize + adjustment) as usize,
                }
            });
            lexicals.push(Lexical {
                target: lexical.target,
                names: lexical.names.clone(),
                assignment,
                ready_at: end,
                is_const: lexical.is_const,
            });
        }
        if !unit.directive || return_value {
            let inserted = index >= directive_units && index < directive_units + kept_units + reset_units;
            let laid_out = if inserted { None } else { print::print_statement(&meta_code[start..end], 1).map(|printed| printed.text) };
            statement_text.push(match laid_out {
                // The completion value is quoted without `value: `: the lines
                // between `__proto__: null,` and the closing brace.
                Some(printed) if return_value => {
                    let lines: Vec<&str> = printed.lines().collect();
                    let value: Vec<&str> = lines.get(2..lines.len().saturating_sub(1)).unwrap_or(&[]).to_vec();
                    let joined = value.join("\n");
                    joined.trim_start().strip_prefix("value: ").unwrap_or(joined.trim_start()).to_owned()
                }
                Some(printed) => printed.trim_start().to_owned(),
                None if return_value => {
                    let (a, b) = unit.value.expect("final expression");
                    printed(&format!("({});", &unit.text[a..b])).trim_end_matches(';').to_owned()
                }
                None if inserted => unit.text.clone(),
                None => printed(&unit.text),
            });
            statement_spans.push(Span { start, end });
            facts.push(StatementFacts { assigned: unit.assigned.clone() });
        }
    }
    let body_end = meta_code.len() + 1;
    meta_code.push_str("})()");
    let mut usable_from = HashMap::new();
    for (target, is_const, names, index) in uninitialized {
        let ready_at = statement_spans.get(index).map_or(usize::MAX, |span| span.start);
        for name in &names {
            if index < statement_spans.len() {
                usable_from.insert(name.clone(), index);
            }
        }
        lexicals.push(Lexical { target, names, assignment: None, ready_at, is_const });
    }
    let assigned: HashSet<&str> = facts.iter().flat_map(|fact| fact.assigned.iter().map(String::as_str)).collect();
    let bare = outer.iter().filter(|name| !assigned.contains(name.as_str())).cloned().collect();
    let block_functions = nested.block_functions.iter().filter_map(|function| {
        let (start, end) = function.emitted?;
        Some(Span {
            start: edit_positions[start.edit]? + start.offset,
            end: edit_positions[end.edit]? + end.offset,
        })
    }).collect();
    let meta = TransformMeta {
        code: meta_code,
        wrapper: Span { start: wrapper_start + 1, end: body_end },
        wrapper_body: Span { start: body_start, end: body_end },
        result,
        lexicals,
        copies,
        block_functions,
        statements: facts,
        outer_declarations: outer,
        kept_helpers: kept,
        bare,
        usable_from,
        bindings: bindings.clone(),
        store: binding_store.to_owned(),
        lenient,
        resets: reset_spans,
        statement_text,
    };

    let mut instrumented = String::new();
    let mut previous = wrapper_start;
    for (index, span) in statement_spans.iter().enumerate() {
        instrumented.push_str(&meta.code[previous..span.start]);
        instrumented.push_str(&format!("{binding_store}({index});"));
        let statement = &meta.code[span.start..span.end];
        let inserted = meta.resets.iter().any(|reset| reset.start == span.start);
        match print::print_statement(statement, 1).filter(|_| !inserted) {
            Some(printed) => instrumented.push_str(printed.registering.trim_start()),
            None => instrumented.push_str(statement),
        }
        previous = span.end;
    }
    instrumented.push_str(&meta.code[previous..]);
    let store_name = serde_json::to_string(binding_store).expect("identifier is valid JSON");
    let source = format!(
        "{}(({binding_store})=>{{delete this[{store_name}];return ({instrumented})}})(this[{store_name}])",
        &meta.code[..wrapper_start]
    );
    Ok(Transformed { source, bindings: next, meta })
}

#[cfg(test)]
mod tests {
    use super::*;
    use boa_engine::{builtins::promise::PromiseState, object::builtins::JsPromise, Context, JsValue, Source};

    fn run(context: &mut Context, bindings: &mut Bindings, code: &str) -> JsValue {
        context
            .eval(Source::from_bytes("globalThis.__repl_progress = () => {}; if (!globalThis.__srcText) globalThis.__srcText = c => c;"))
            .unwrap();
        let transformed = transform(code, bindings, "__repl_progress").unwrap();
        let value = context.eval(Source::from_bytes(&transformed.source)).unwrap();
        *bindings = transformed.bindings;
        let promise = JsPromise::from_object(value.as_object().unwrap().clone()).unwrap();
        context.run_jobs().unwrap();
        match promise.state() {
            PromiseState::Fulfilled(value) => match value.as_object() {
                Some(object) if object.prototype().is_none() => {
                    object.get(boa_engine::js_string!("value"), context).unwrap()
                }
                _ => value,
            },
            other => panic!("unexpected promise state: {other:?}"),
        }
    }

    #[test]
    fn persistent_declarations_and_await() {
        let mut context = Context::default();
        let mut bindings = Bindings::default();
        assert_eq!(run(&mut context, &mut bindings, "let a = 2;").as_number(), Some(2.0));
        assert_eq!(run(&mut context, &mut bindings, "var b = 3;").as_number(), Some(3.0));
        run(&mut context, &mut bindings, "function f() { return a + b; }");
        run(&mut context, &mut bindings, "class C { value() { return f(); } }");
        assert_eq!(run(&mut context, &mut bindings, "await Promise.resolve(new C().value())").as_number(), Some(5.0));
        assert_eq!(run(&mut context, &mut bindings, "a = 7; f()").as_number(), Some(10.0));
    }

    #[test]
    fn bare_let_resets_and_block_let_does_not() {
        let mut context = Context::default();
        let mut bindings = Bindings::default();
        run(&mut context, &mut bindings, "let value = 4;");
        assert!(run(&mut context, &mut bindings, "let value; value").is_undefined());
        run(&mut context, &mut bindings, "value = 4;");
        assert_eq!(run(&mut context, &mut bindings, "{ let value = 9; } value").as_number(), Some(4.0));
    }

    #[test]
    fn nested_var_and_loop_state_persist() {
        let mut context = Context::default();
        let mut bindings = Bindings::default();
        assert_eq!(run(&mut context, &mut bindings, "if (true) { var x = 5; } x").as_number(), Some(5.0));
        assert_eq!(run(&mut context, &mut bindings, "for (var i of [2,3]) {} i").as_number(), Some(3.0));
        assert_eq!(run(&mut context, &mut bindings, "x + i").as_number(), Some(8.0));
    }

    #[test]
    fn bun_completion_and_object_literal() {
        let mut context = Context::default();
        let mut bindings = Bindings::default();
        assert_eq!(run(&mut context, &mut bindings, "const n = 3").as_number(), Some(3.0));
        assert_eq!(run(&mut context, &mut bindings, "n = 4; n").as_number(), Some(4.0));
        assert_eq!(run(&mut context, &mut bindings, "return 9").as_number(), Some(9.0));
        assert!(run(&mut context, &mut bindings, "if (true) { 3 }").is_undefined());
        let value = run(&mut context, &mut bindings, "{answer: await Promise.resolve(42)}");
        let value = value.as_object().unwrap();
        assert_eq!(value.get(boa_engine::js_string!("answer"), &mut context).unwrap().as_number(), Some(42.0));
    }

    #[test]
    fn function_source_text_is_buns_layout() {
        let mut context = Context::default();
        let mut bindings = Bindings::default();
        let text = |context: &mut Context, bindings: &mut Bindings, code: &str| {
            run(context, bindings, code).as_string().unwrap().to_std_string_escaped()
        };
        assert_eq!(
            text(&mut context, &mut bindings, "function f(a,b){const c=a+b;if(c>1){return c}return -c}\nString(f)"),
            "function f(a, b) {\n    const c = a + b;\n    if (c > 1) {\n      return c;\n    }\n    return -c;\n  }"
        );
        assert_eq!(
            text(&mut context, &mut bindings, "class C { m(){ return 'x' } }\nString(C.prototype.m)"),
            "m() {\n      return \"x\";\n    }"
        );
        assert_eq!(text(&mut context, &mut bindings, "String((a)=>a*2)"), "(a) => a * 2");
    }

    #[test]
    fn module_loading_is_refused() {
        for code in ["import('foo')", "require('foo')", "import x from 'foo'"] {
            let error = transform(code, &Bindings::default(), "__repl_progress").err().unwrap();
            assert!(error.message.starts_with("Module loading ("));
        }
    }

    #[test]
    fn syntax_error_includes_location() {
        let error = transform("const x = ;", &Bindings::default(), "__repl_progress").err().unwrap();
        assert_eq!(error.line, 1);
        assert_eq!(error.column, 11);
        assert!(error.message.contains("Unexpected ;"));
    }
}
