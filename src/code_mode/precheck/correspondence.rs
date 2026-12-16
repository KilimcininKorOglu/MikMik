use super::estree::{self as t, Node};
use super::TransformMeta;

const NOT_AS_WRITTEN: &str = "REPL would have run it differently from how it is written. That happens, for example, with __dirname, __filename, module.require, export, a function declared in a switch case, and a script that starts with { and is not one object. Write that part another way.";

const SUPER_WRITE_HINT: &str = "Write this.x = value where x has no setter, or Reflect.set(Parent.prototype, 'x', value, this). In a static method, use Parent in place of Parent.prototype.";

pub(super) fn refusal_text(message: &str) -> String {
    format!("The script did not run: {message}")
}

fn refusal_text_at(code: &str, message: &str, at: usize) -> String {
    let line = code[..at.min(code.len())].matches('\n').count() + 1;
    format!("The script did not run: {message} The first difference is near line {line}.")
}

fn label_message(name: &str) -> String {
    format!("it declares the function {name} right after a label, or in an if with no braces. Remove the label or add the braces. To return an object, put it in parentheses.")
}

fn labeled_function(program: Node<'_>) -> Option<(String, usize)> {
    let mut found: Option<(String, usize)> = None;
    t::full(program, |node, _, _| {
        if t::ty(node) != "LabeledStatement" {
            return;
        }
        let Some(body) = t::field(node, "body").filter(|b| t::ty(b) == "FunctionDeclaration") else { return };
        if found.as_ref().map_or(true, |(_, at)| t::start(node) < *at) {
            found = Some((t::name(&body["id"]).to_owned(), t::start(node)));
        }
    });
    found
}

fn written<'a>(node: Node<'a>) -> Vec<Node<'a>> {
    let f = |k: &str| t::field(node, k);
    match t::ty(node) {
        "AssignmentExpression" | "AssignmentPattern" | "ForInStatement" | "ForOfStatement" => f("left").into_iter().collect(),
        "UpdateExpression" | "RestElement" => f("argument").into_iter().collect(),
        "UnaryExpression" if node["operator"] == "delete" => f("argument").into_iter().collect(),
        "ArrayPattern" => t::items(node, "elements").iter().filter(|e| !e.is_null()).collect(),
        "ObjectPattern" => t::items(node, "properties")
            .iter()
            .filter_map(|p| if t::ty(p) == "RestElement" { t::field(p, "argument") } else { t::field(p, "value") })
            .collect(),
        _ => Vec::new(),
    }
}

fn super_write(program: Node<'_>) -> Option<usize> {
    let mut first: Option<usize> = None;
    t::full(program, |node, _, _| {
        for child in written(node) {
            if t::ty(child) == "MemberExpression" && t::field(child, "object").is_some_and(|o| t::ty(o) == "Super") {
                first = Some(first.map_or(t::start(child), |f| f.min(t::start(child))));
            }
        }
    });
    first
}

fn line_of(text: &str, offset: usize) -> usize {
    let before = &text[..offset.min(text.len())];
    let mut lines = 1;
    let mut chars = before.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines += 1;
            }
            '\n' | '\u{2028}' | '\u{2029}' => lines += 1,
            _ => {}
        }
    }
    lines
}

fn super_member_write(code: &str, program: Option<Node<'_>>) -> Option<String> {
    let mut at = program.and_then(super_write);
    let mut text = code.to_owned();
    if at.is_none() {
        let wrapped = format!("({code}\n)");
        if let Some(tree) = t::parse_submission(&wrapped) {
            at = super_write(&tree);
            text = wrapped;
        }
    }
    let at = at?;
    let place = format!("line {}", line_of(&text, at));
    Some(format!("{place} writes to a member of super, which REPL does not support. {SUPER_WRITE_HINT}"))
}

fn mismatch(program: Node<'_>) -> Option<usize> {
    let mut found: Option<usize> = None;
    let mut note = |at: usize| found = Some(found.map_or(at, |f| f.min(at)));
    let body = t::items(program, "body");
    let directives: Vec<&serde_json::Value> = body.iter().take_while(|s| s.get("directive").is_some_and(|d| !d.is_null())).collect();
    if !directives.is_empty() || body.iter().any(|s| s.get("directive").is_some()) {
        let raw_strict = directives.iter().filter(|d| d["directive"] == "use strict").count();
        let cooked_strict = directives.iter().all(|d| d["expression"]["value"] == "use strict");
        let produces_unit = |s: &serde_json::Value| match t::ty(s) {
            "EmptyStatement" => false,
            "VariableDeclaration" => t::items(s, "declarations").iter().any(|d| t::field(d, "init").is_some()),
            _ => true,
        };
        let statement_follows = body[directives.len()..].iter().any(produces_unit);
        let printed = usize::from(cooked_strict && !directives.is_empty() && statement_follows);
        if raw_strict != printed {
            note(t::start(directives[0]));
        }
    }
    let scopes = t::Scopes::build(program);
    let declared = |name: &str| scopes.iter().any(|(_, names)| names.contains(name));
    t::full(program, |node, ancestors, _| {
        let parent = ancestors.len().checked_sub(2).map(|i| ancestors[i]);
        match t::ty(node) {
            "FunctionDeclaration" | "FunctionExpression" | "ArrowFunctionExpression" => {
                if let Some(first) = t::field(node, "body").filter(|b| t::ty(b) == "BlockStatement").and_then(|b| t::items(b, "body").first()) {
                    if first["directive"] == "use strict" {
                        note(t::start(first));
                    }
                }
                if t::ty(node) == "FunctionDeclaration"
                    && parent.is_some_and(|p| t::ty(p) == "SwitchCase")
                    && !t::flag(node, "async")
                    && !t::flag(node, "generator")
                {
                    note(t::start(node));
                }
            }
            "AssignmentExpression" => {
                if let Some(left) = t::field(node, "left").filter(|l| t::ty(l) == "Identifier") {
                    if node["operator"] == "=" && t::name(left) == "Infinity" && !declared("Infinity") {
                        note(t::start(node));
                    }
                    if t::field(node, "right").is_some_and(|r| matches!(t::ty(r), "FunctionExpression" | "ArrowFunctionExpression" | "ClassExpression"))
                        && t::start(left) != t::start(node)
                    {
                        note(t::start(node));
                    }
                }
            }
            "ForInStatement" => {
                let init = t::field(node, "left")
                    .filter(|l| t::ty(l) == "VariableDeclaration")
                    .is_some_and(|l| t::items(l, "declarations").iter().any(|d| t::field(d, "init").is_some()));
                if init {
                    note(t::start(node));
                }
            }
            "Identifier" if matches!(t::name(node), "__dirname" | "__filename") && !declared(t::name(node)) => {
                if !parent.is_some_and(|p| t::ty(p) == "MemberExpression" && !t::flag(p, "computed") && t::field(p, "property").is_some_and(|q| t::same(q, node))) {
                    note(t::start(node));
                }
            }
            "MemberExpression" => {
                let module = t::field(node, "object").filter(|o| t::ty(o) == "Identifier" && t::name(o) == "module");
                let require = t::field(node, "property").filter(|p| !t::flag(node, "computed") && t::ty(p) == "Identifier" && t::name(p) == "require");
                if module.is_some() && require.is_some() && !declared("module") {
                    note(t::start(node));
                }
            }
            "BlockStatement" => {
                let mut names: Vec<&str> = Vec::new();
                for statement in t::items(node, "body") {
                    if t::ty(statement) == "FunctionDeclaration" && !t::flag(statement, "async") && !t::flag(statement, "generator") {
                        let name = t::name(&statement["id"]);
                        if names.contains(&name) {
                            note(t::start(statement));
                        }
                        names.push(name);
                    }
                }
            }
            _ => {}
        }
    });
    found
}

pub(super) fn function_in_eval_block(program: Node<'_>) -> Option<String> {
    let mut message: Option<String> = None;
    t::full(program, |node, ancestors, _| {
        if message.is_some() || t::ty(node) != "FunctionDeclaration" || t::flag(node, "async") || t::flag(node, "generator") {
            return;
        }
        let Some(parent) = ancestors.len().checked_sub(2).map(|i| ancestors[i]) else { return };
        if t::ty(parent) != "BlockStatement" {
            return;
        }
        // A block that is not a function body: the grandparent is not a function.
        if ancestors.len().checked_sub(3).map(|i| ancestors[i]).is_some_and(t::is_function) {
            return;
        }
        let mut direct_eval = false;
        t::full(parent, |inner, _, _| {
            if t::ty(inner) == "CallExpression"
                && t::field(inner, "callee").is_some_and(|c| t::ty(c) == "Identifier" && t::name(c) == "eval")
            {
                direct_eval = true;
            }
        });
        if direct_eval {
            let name = t::name(&node["id"]);
            message = Some(refusal_text(&format!("it declares the function {name} in a block that contains a call of eval. REPL can't run eval. Remove the call, or declare the function outside the block.")));
        }
    });
    message
}

fn parser_only_error(code: &str, message: &str, at: usize) -> String {
    let say = |text: &str, offset: usize| crate::code_mode::transform::parse_failure_text(code, offset, text);
    match message {
        m if m.starts_with("Invalid regular expression") => say(m, at),
        "Unexpected import.meta expression" => say("Cannot use 'import.meta' outside a module", at),
        "'with' statements are not allowed" => say("'with' in strict mode", at),
        "Delete of an unqualified identifier in strict mode." => {
            let start = code[..at.min(code.len())].rfind("delete").unwrap_or(at);
            say("Deleting local variable in strict mode", start)
        }
        "Multiple constructor implementations are not allowed." => say("Duplicate constructor in the same class", at),
        "Unexpected new.target expression" => say("'new.target' can only be used in functions and class static block", at),
        m if m.starts_with("Label `") => {
            let name = m.split('`').nth(1).unwrap_or("");
            say(&format!("Label '{name}' is already declared"), at)
        }
        "Invalid optional chain from new expression." => say("Optional chaining cannot appear in the callee of new expressions", at),
        m if m.starts_with("`await` is only allowed within async functions") => {
            say("Unexpected token", super::estree::skip_trivia(code, at + "await".len()))
        }
        "'export statement' declaration can only be used at the top level of a module" => {
            let rest = code.trim_start();
            if rest.starts_with("export") && rest["export".len()..].trim_start().starts_with("default") {
                "The script did not run: it failed to parse, so nothing in it was executed.\n  'import' and 'export' may only appear at the top level".to_owned()
            } else {
                refusal_text(NOT_AS_WRITTEN)
            }
        }
        _ => refusal_text(NOT_AS_WRITTEN),
    }
}

pub(super) fn refusal(code: &str, meta: &TransformMeta, program: Option<Node<'_>>) -> Option<String> {
    if let Some(message) = super_member_write(code, program) {
        return Some(refusal_text(&message));
    }
    if let Some((message, at)) = &meta.lenient {
        return Some(parser_only_error(code, message, *at));
    }
    let program = program?;
    let at = mismatch(program);
    let label = labeled_function(program);
    match (at, label) {
        (Some(at), Some((name, label_at))) if label_at < at => Some(refusal_text_at(code, &label_message(&name), label_at)),
        (Some(at), _) => Some(refusal_text_at(code, NOT_AS_WRITTEN, at)),
        (None, Some((name, label_at))) => Some(refusal_text_at(code, &label_message(&name), label_at)),
        (None, None) => None,
    }
}
