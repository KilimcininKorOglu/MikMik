use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrowFunctionExpression, BlockStatement, CatchClause, ForInStatement, ForOfStatement, ForStatement, Function, PropertyDefinition,
    StaticBlock, SwitchStatement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::scope::ScopeFlags;

pub(crate) const MAX_SCOPES: usize = 2000;
const EXCERPT: usize = 80;
const MAX_BRACKETS: usize = 2500;
const MAX_PARSED_BRACKETS: usize = 20_000;
const STACK: usize = 512 * 1024 * 1024;

const SCOPES_PAST: &str = "code nested too deep to scan: more than 2000 scopes (functions, blocks, loops) open inside one another";
const PARSER_STOPPED: &str = "code nested too deep to scan (the parser stopped: Maximum call stack size exceeded.)";

pub(crate) fn refusal(plugin: &str, file: &Path, line: Option<usize>, excerpt: Option<&str>, construct: &str) -> String {
    let at = match (line, excerpt) {
        (None, _) => String::new(),
        (Some(line), None) => format!(":{line}"),
        (Some(line), Some(excerpt)) => format!(", compiled line {line} `{excerpt}`"),
    };
    format!(
        "{plugin}: {}{at}: {construct}; $ is always spelled $.noun.event(...) at the call site, on is always on(\"<event>\", hook), and next.to always next.to(e, \"<tier>\")",
        file.display()
    )
}

pub(crate) fn excerpt(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.encode_utf16().count() <= EXCERPT {
        return trimmed.to_string();
    }
    let mut units = 0;
    let kept: String = trimmed.chars().take_while(|ch| {
        units += ch.len_utf16();
        units <= EXCERPT
    }).collect();
    format!("{kept}...")
}

pub(crate) fn line_of(text: &str, offset: usize) -> usize {
    let mut line = 1;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if at >= offset {
            break;
        }
        match ch {
            '\r' => {
                if let Some((next, '\n')) = chars.peek().copied() {
                    if next >= offset {
                        break;
                    }
                    chars.next();
                }
                line += 1;
            }
            '\n' | '\u{2028}' | '\u{2029}' => line += 1,
            _ => {}
        }
    }
    line
}

fn bracket_depth(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut stack: Vec<u8> = Vec::new();
    let mut deepest = 0;
    // Whether a `/` here starts a regular expression.
    let mut regex_may_start = true;
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        match byte {
            b'/' if bytes.get(at + 1) == Some(&b'/') => {
                while at < bytes.len() && bytes[at] != b'\n' {
                    at += 1;
                }
                continue;
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                at += 2;
                while at + 1 < bytes.len() && !(bytes[at] == b'*' && bytes[at + 1] == b'/') {
                    at += 1;
                }
                at += 2;
                continue;
            }
            b'/' if regex_may_start => {
                at += 1;
                let mut class = false;
                while at < bytes.len() && bytes[at] != b'\n' {
                    match bytes[at] {
                        b'\\' => at += 1,
                        b'[' => class = true,
                        b']' => class = false,
                        b'/' if !class => break,
                        _ => {}
                    }
                    at += 1;
                }
                at += 1;
                regex_may_start = false;
                continue;
            }
            b'\'' | b'"' => {
                at += 1;
                while at < bytes.len() && bytes[at] != byte && bytes[at] != b'\n' {
                    if bytes[at] == b'\\' {
                        at += 1;
                    }
                    at += 1;
                }
                at += 1;
                regex_may_start = false;
                continue;
            }
            b'`' => {
                stack.push(b'`');
                at += 1;
                at = template_text(bytes, at, &mut stack);
                deepest = deepest.max(nesting(&stack));
                regex_may_start = false;
                continue;
            }
            b'(' | b'[' | b'{' => {
                stack.push(byte);
                deepest = deepest.max(nesting(&stack));
                regex_may_start = true;
            }
            b')' | b']' => {
                stack.pop();
                regex_may_start = false;
            }
            b'}' => {
                match stack.pop() {
                    // The `}` closing a `${`: the template's text goes on.
                    Some(b'$') => {
                        at = template_text(bytes, at + 1, &mut stack);
                        deepest = deepest.max(nesting(&stack));
                        regex_may_start = false;
                        continue;
                    }
                    _ => regex_may_start = true,
                }
            }
            b' ' | b'\t' | b'\r' | b'\n' => {}
            byte if byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' => {
                let start = at;
                while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_' || bytes[at] == b'$') {
                    at += 1;
                }
                // After a keyword that takes an expression, `/` starts a regex.
                regex_may_start = matches!(&text[start..at], "return" | "typeof" | "instanceof" | "in" | "of" | "new" | "delete" | "void" | "throw" | "case" | "do" | "else" | "yield" | "await");
                continue;
            }
            _ => regex_may_start = true,
        }
        at += 1;
    }
    deepest
}

fn nesting(stack: &[u8]) -> usize {
    stack.iter().filter(|open| **open != b'`').count()
}

fn template_text(bytes: &[u8], mut at: usize, stack: &mut Vec<u8>) -> usize {
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'`' => {
                if stack.last() == Some(&b'`') {
                    stack.pop();
                }
                return at + 1;
            }
            b'$' if bytes.get(at + 1) == Some(&b'{') => {
                stack.push(b'$');
                return at + 2;
            }
            _ => at += 1,
        }
    }
    at
}

struct Scopes {
    depth: usize,
    past: Option<Span>,
}

impl Scopes {
    fn enter(&mut self, span: Span) -> bool {
        if self.past.is_some() {
            return false;
        }
        self.depth += 1;
        if self.depth > MAX_SCOPES + 1 {
            self.past = Some(span);
            return false;
        }
        true
    }
}

impl<'a> Visit<'a> for Scopes {
    fn visit_block_statement(&mut self, it: &BlockStatement<'a>) {
        if self.enter(it.span) {
            walk::walk_block_statement(self, it);
            self.depth -= 1;
        }
    }

    fn visit_for_statement(&mut self, it: &ForStatement<'a>) {
        if self.enter(it.span) {
            walk::walk_for_statement(self, it);
            self.depth -= 1;
        }
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        if self.enter(it.span) {
            walk::walk_for_in_statement(self, it);
            self.depth -= 1;
        }
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if self.enter(it.span) {
            walk::walk_for_of_statement(self, it);
            self.depth -= 1;
        }
    }

    fn visit_switch_statement(&mut self, it: &SwitchStatement<'a>) {
        if self.enter(it.span) {
            walk::walk_switch_statement(self, it);
            self.depth -= 1;
        }
    }

    fn visit_catch_clause(&mut self, it: &CatchClause<'a>) {
        if self.enter(it.span) {
            if let Some(param) = &it.param {
                self.visit_catch_parameter(param);
            }
            // `block(!1)`: the body opens no scope of its own.
            self.visit_statements(&it.body.body);
            self.depth -= 1;
        }
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        if self.enter(it.span) {
            walk::walk_function(self, it, flags);
            self.depth -= 1;
        }
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        if self.enter(it.span) {
            walk::walk_arrow_function_expression(self, it);
            self.depth -= 1;
        }
    }

    fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
        let Some(value) = &it.value else {
            walk::walk_property_definition(self, it);
            return;
        };
        if self.enter(value.span()) {
            walk::walk_property_definition(self, it);
            self.depth -= 1;
        }
    }

    fn visit_static_block(&mut self, it: &StaticBlock<'a>) {
        if self.enter(it.span) {
            walk::walk_static_block(self, it);
            self.depth -= 1;
        }
    }
}

fn scope_past(compiled: &str) -> Option<usize> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, compiled, SourceType::mjs()).parse();
    if (&parsed.diagnostics).into_iter().next().is_some() {
        return None;
    }
    let mut scopes = Scopes { depth: 1, past: None };
    scopes.visit_program(&parsed.program);
    scopes.past.map(|span| span.start as usize)
}

fn check(plugin: &str, path: &Path, compiled: &str) -> Result<(), String> {
    let stopped = || refusal(plugin, path, None, None, PARSER_STOPPED);
    let brackets = bracket_depth(compiled);
    if brackets > MAX_PARSED_BRACKETS {
        return Err(stopped());
    }
    if let Some(offset) = scope_past(compiled) {
        let line = line_of(compiled, offset);
        let quoted = (crate::mods::transform::loader_for(path) != crate::mods::transform::Loader::Js)
            .then(|| excerpt(compiled.split('\n').nth(line - 1).unwrap_or_default()));
        return Err(refusal(plugin, path, Some(line), quoted.as_deref(), SCOPES_PAST));
    }
    if brackets > MAX_BRACKETS {
        return Err(stopped());
    }
    Ok(())
}

pub(crate) fn compiled(plugin: &str, path: &Path, source: &str) -> Result<String, String> {
    guarded(plugin, path, source)?.map_err(|error| format!("{}: {error}", path.display()))
}

pub(crate) fn nesting_refusal(plugin: &str, path: &Path, source: &str) -> Option<String> {
    guarded(plugin, path, source).err()
}

fn guarded(plugin: &str, path: &Path, source: &str) -> Result<Result<String, String>, String> {
    if bracket_depth(source) > MAX_PARSED_BRACKETS {
        return Err(refusal(plugin, path, None, None, PARSER_STOPPED));
    }
    let (plugin, path, source) = (plugin.to_string(), path.to_path_buf(), source.to_string());
    let shown = path.display().to_string();
    std::thread::Builder::new()
        .name("hooks-module-depth".into())
        .stack_size(STACK)
        .spawn(move || -> Result<Result<String, String>, String> {
            let compiled = match crate::mods::transform::compile(&path, &source) {
                Ok(compiled) => compiled,
                Err(error) => return Ok(Err(error)),
            };
            check(&plugin, &path, &compiled)?;
            Ok(Ok(compiled))
        })
        .map_err(|error| format!("{shown}: could not start the scan: {error}"))?
        .join()
        .map_err(|_| format!("{shown}: the scan failed"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(depth: usize) -> String {
        format!("export const register = () => {{}}\n{}{}\n", "{".repeat(depth), "}".repeat(depth))
    }

    #[test]
    fn a_module_nested_too_deep_names_its_file_instead_of_overflowing() {
        let path = Path::new("/plugins/deep/hooks/register.js");
        assert!(compiled("deep", path, &blocks(2000)).is_ok());
        let refused = compiled("deep", path, &blocks(2001)).unwrap_err();
        assert_eq!(
            refused,
            "deep: /plugins/deep/hooks/register.js:2: code nested too deep to scan: more than 2000 scopes (functions, blocks, loops) open inside one another; $ is always spelled $.noun.event(...) at the call site, on is always on(\"<event>\", hook), and next.to always next.to(e, \"<tier>\")"
        );
        let refused = compiled("deep", path, &blocks(30_000)).unwrap_err();
        assert!(refused.starts_with("deep: /plugins/deep/hooks/register.js: code nested too deep to scan (the parser stopped: Maximum call stack size exceeded.); $ is always spelled"), "{refused}");
        let arrays = format!("export const x = {}0{}\n", "[".repeat(3000), "]".repeat(3000));
        assert!(compiled("deep", path, &arrays).unwrap_err().contains("(the parser stopped: Maximum call stack size exceeded.)"));
    }

    #[test]
    fn functions_count_once_and_a_compiled_file_quotes_its_line() {
        let nested = |depth: usize| format!("{}{}", "function f() {".repeat(depth), "}".repeat(depth));
        let path = Path::new("/p/hooks/register.ts");
        assert!(compiled("p", path, &nested(2000)).is_ok());
        let refused = compiled("p", path, &format!("const a: number = 1;\n{}", nested(2001))).unwrap_err();
        assert!(refused.starts_with("p: /p/hooks/register.ts, compiled line "), "{refused}");
        assert!(refused.contains("`: code nested too deep to scan: more than 2000 scopes (functions, blocks, loops)"), "{refused}");
        let catches = format!("{}{}", "try {} catch {".repeat(2000), "}".repeat(2000));
        assert!(compiled("p", Path::new("/p/a.js"), &catches).is_ok());
    }

    #[test]
    fn strings_comments_and_regexes_do_not_count_as_nesting() {
        assert_eq!(bracket_depth("const a = '((('; // [[[\n/* {{{ */ const r = /[(]{2}/; f(`${g(1)}`)"), 3);
        assert_eq!(line_of("a\r\nb\u{2028}c\nd", 7), 3);
        assert_eq!(excerpt(&"x".repeat(90)), format!("{}...", "x".repeat(80)));
    }
}
