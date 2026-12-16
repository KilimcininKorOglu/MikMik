use oxc_allocator::Allocator;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;
use serde_json::Value;

// Operator precedence levels, as the printer ranks them.
const LOWEST: u8 = 0;
const COMMA: u8 = 1;
const ASSIGN: u8 = 4;
const CONDITIONAL: u8 = 5;
const NULLISH: u8 = 6;
const LOGICAL_OR: u8 = 7;
const LOGICAL_AND: u8 = 8;
const BIT_OR: u8 = 9;
const BIT_XOR: u8 = 10;
const BIT_AND: u8 = 11;
const EQUALS: u8 = 12;
const COMPARE: u8 = 13;
const SHIFT: u8 = 14;
const ADD: u8 = 15;
const MULTIPLY: u8 = 16;
const EXPONENT: u8 = 17;
const PREFIX: u8 = 18;
const POSTFIX: u8 = 19;
const NEW: u8 = 20;
const CALL: u8 = 21;

const FORBID_IN: u8 = 1;
const FORBID_CALL: u8 = 2;

fn ty(node: &Value) -> &str {
    node["type"].as_str().unwrap_or("")
}

fn text<'a>(node: &'a Value, key: &str) -> &'a str {
    node[key].as_str().unwrap_or("")
}

fn child<'a>(node: &'a Value, key: &str) -> Option<&'a Value> {
    node.get(key).filter(|value| !value.is_null())
}

fn list<'a>(node: &'a Value, key: &str) -> &'a [Value] {
    node.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn flag(node: &Value, key: &str) -> bool {
    node.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn start(node: &Value) -> usize {
    node["start"].as_u64().unwrap_or(0) as usize
}

fn end(node: &Value) -> usize {
    node["end"].as_u64().unwrap_or(0) as usize
}

fn binary_level(op: &str) -> u8 {
    match op {
        "??" => NULLISH,
        "||" => LOGICAL_OR,
        "&&" => LOGICAL_AND,
        "|" => BIT_OR,
        "^" => BIT_XOR,
        "&" => BIT_AND,
        "==" | "!=" | "===" | "!==" => EQUALS,
        "<" | "<=" | ">" | ">=" | "in" | "instanceof" => COMPARE,
        "<<" | ">>" | ">>>" => SHIFT,
        "+" | "-" => ADD,
        "*" | "/" | "%" => MULTIPLY,
        "**" => EXPONENT,
        _ => LOWEST,
    }
}

fn number(value: f64) -> String {
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if value.fract() == 0.0 && (1e4..=1e9).contains(&value) {
        let exponent = value.log10().round() as i32;
        if 10f64.powi(exponent) == value {
            return format!("1e{exponent}");
        }
    }
    format!("{value}")
}

fn identifier_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else { return false };
    (first == '_' || first == '$' || first.is_alphabetic()) && chars.all(|c| c == '_' || c == '$' || c.is_alphanumeric())
}

fn quoted(value: &str) -> String {
    let (mut single, mut double, mut backtick) = (0usize, 0usize, 0usize);
    let chars: Vec<char> = value.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        match chars[at] {
            '\n' => {
                single += 1;
                double += 1;
            }
            '\'' => single += 1,
            '"' => double += 1,
            '`' => backtick += 1,
            '$' if chars.get(at + 1) == Some(&'{') => backtick += 1,
            _ => {}
        }
        at += 1;
    }
    let mut quote = '"';
    if double > single {
        quote = '\'';
    }
    if backtick < single.min(double) {
        quote = '`';
    }
    let mut out = String::new();
    out.push(quote);
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' if quote == '`' => out.push('\n'),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' if quote == '`' => out.push('\t'),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\u{b}' => out.push_str("\\v"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            '`' if quote == '`' => out.push_str("\\`"),
            '$' if quote == '`' && chars.get(at + 1) == Some(&'{') => out.push_str("\\$"),
            '\'' if quote == '\'' => out.push_str("\\'"),
            '"' if quote == '"' => out.push_str("\\\""),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02X}", c as u32)),
            c if (c as u32) > 0xffff => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04X}"));
                }
            }
            c => out.push(c),
        }
        at += 1;
    }
    out.push(quote);
    out
}

struct Printer<'a> {
    source: &'a str,
    out: String,
    depth: usize,
    statement_start: usize,
    arrow_start: usize,
    rebound: bool,
    register: bool,
    function_depth: isize,
}

impl<'a> Printer<'a> {
    fn new(source: &'a str) -> Self {
        Printer { source, out: String::new(), depth: 0, statement_start: usize::MAX, arrow_start: usize::MAX, rebound: false, register: false, function_depth: 0 }
    }

    fn push(&mut self, text: &str) {
        self.out.push_str(text);
    }

    fn indent(&mut self) {
        for _ in 0..self.depth {
            self.out.push_str("  ");
        }
    }

    fn separated(&mut self, text: &str) {
        let last = self.out.chars().next_back();
        let first = text.chars().next();
        if matches!((last, first), (Some('+'), Some('+')) | (Some('-'), Some('-'))) {
            self.out.push(' ');
        }
        self.out.push_str(text);
    }

    fn global_value(&self, node: &Value, name: &str) -> bool {
        !self.rebound && ty(node) == "Identifier" && text(node, "name") == name
    }

    fn statements(&mut self, nodes: &[Value]) {
        let mut printed = 0;
        for node in nodes {
            if ty(node) == "EmptyStatement" {
                continue;
            }
            // A class declaration after another statement stands apart.
            if ty(node) == "ClassDeclaration" && (printed > 0 || self.function_depth > 0) {
                self.push("\n");
            }
            self.statement(node);
            printed += 1;
        }
    }

    fn block(&mut self, nodes: &[Value], empty_inline: bool) {
        if empty_inline && nodes.iter().all(|node| ty(node) == "EmptyStatement") {
            self.push("{}");
            return;
        }
        self.push("{\n");
        self.depth += 1;
        self.statements(nodes);
        self.depth -= 1;
        self.indent();
        self.push("}");
    }

    fn body(&mut self, node: &Value) {
        if ty(node) == "BlockStatement" {
            self.push(" ");
            self.block(list(node, "body"), true);
            self.push("\n");
        } else {
            self.push("\n");
            self.depth += 1;
            if ty(node) == "EmptyStatement" {
                self.indent();
                self.push(";\n");
            } else {
                self.statement(node);
            }
            self.depth -= 1;
        }
    }

    fn statement(&mut self, node: &Value) {
        self.indent();
        self.statement_start = self.out.len();
        match ty(node) {
            "ExpressionStatement" => {
                self.expression(&node["expression"], LOWEST, 0);
                self.push(";\n");
            }
            "BlockStatement" => {
                self.block(list(node, "body"), true);
                self.push("\n");
            }
            "VariableDeclaration" => {
                self.declaration(node, 0);
                self.push(";\n");
            }
            "FunctionDeclaration" => {
                self.function(node, true);
                self.push("\n");
            }
            "ClassDeclaration" => {
                self.class(node);
                self.push("\n");
            }
            "ReturnStatement" => {
                self.push("return");
                let argument = child(node, "argument").filter(|argument| !self.global_value(argument, "undefined"));
                if let Some(argument) = argument {
                    self.push(" ");
                    self.expression(argument, LOWEST, 0);
                }
                self.push(";\n");
            }
            "ThrowStatement" => {
                self.push("throw ");
                self.expression(&node["argument"], LOWEST, 0);
                self.push(";\n");
            }
            "BreakStatement" | "ContinueStatement" => {
                self.push(if ty(node) == "BreakStatement" { "break" } else { "continue" });
                if let Some(label) = child(node, "label") {
                    self.push(" ");
                    self.push(text(label, "name"));
                }
                self.push(";\n");
            }
            "DebuggerStatement" => self.push("debugger;\n"),
            "EmptyStatement" => self.push(";\n"),
            "LabeledStatement" => {
                self.push(text(&node["label"], "name"));
                self.push(":");
                self.body(&node["body"]);
            }
            "IfStatement" => self.if_statement(node),
            "WhileStatement" => {
                self.push("while (");
                self.expression(&node["test"], LOWEST, 0);
                self.push(")");
                self.body(&node["body"]);
            }
            "DoWhileStatement" => {
                self.push("do");
                let block = ty(&node["body"]) == "BlockStatement";
                self.body(&node["body"]);
                if block {
                    // `do {} while (0)`: the loop's `while` follows the block.
                    self.out.pop();
                    self.push(" ");
                } else {
                    self.indent();
                }
                self.push("while (");
                self.expression(&node["test"], LOWEST, 0);
                self.push(");\n");
            }
            "ForStatement" => {
                self.push("for (");
                if let Some(init) = child(node, "init") {
                    if ty(init) == "VariableDeclaration" {
                        self.declaration(init, FORBID_IN);
                    } else {
                        self.expression(init, LOWEST, FORBID_IN);
                    }
                }
                self.push(";");
                if let Some(test) = child(node, "test") {
                    self.expression(test, LOWEST, 0);
                }
                self.push("; ");
                if let Some(update) = child(node, "update") {
                    self.expression(update, LOWEST, 0);
                }
                self.push(")");
                self.body(&node["body"]);
            }
            "ForInStatement" | "ForOfStatement" => {
                self.push("for ");
                if flag(node, "await") {
                    self.push("await ");
                }
                self.push("(");
                let left = &node["left"];
                if ty(left) == "VariableDeclaration" {
                    self.declaration(left, FORBID_IN);
                } else {
                    self.pattern(left);
                }
                self.push(if ty(node) == "ForInStatement" { " in " } else { " of " });
                self.expression(&node["right"], if ty(node) == "ForOfStatement" { COMMA } else { LOWEST }, 0);
                self.push(")");
                self.body(&node["body"]);
            }
            "SwitchStatement" => {
                self.push("switch (");
                self.expression(&node["discriminant"], LOWEST, 0);
                self.push(") {\n");
                self.depth += 1;
                for case in list(node, "cases") {
                    self.indent();
                    match child(case, "test") {
                        Some(test) => {
                            self.push("case ");
                            self.expression(test, LOWEST, 0);
                            self.push(":");
                        }
                        None => self.push("default:"),
                    }
                    let consequent = list(case, "consequent");
                    if consequent.len() == 1 && ty(&consequent[0]) == "BlockStatement" {
                        self.push(" ");
                        self.block(list(&consequent[0], "body"), true);
                        self.push("\n");
                        continue;
                    }
                    self.push("\n");
                    self.depth += 1;
                    self.statements(consequent);
                    self.depth -= 1;
                }
                self.depth -= 1;
                self.indent();
                self.push("}\n");
            }
            "TryStatement" => {
                self.push("try ");
                self.block(list(&node["block"], "body"), true);
                if let Some(handler) = child(node, "handler") {
                    self.push(" catch");
                    if let Some(param) = child(handler, "param") {
                        self.push(" (");
                        self.pattern(param);
                        self.push(")");
                    }
                    self.push(" ");
                    self.block(list(&handler["body"], "body"), true);
                }
                if let Some(finalizer) = child(node, "finalizer") {
                    self.push(" finally ");
                    self.block(list(finalizer, "body"), true);
                }
                self.push("\n");
            }
            "WithStatement" => {
                self.push("with (");
                self.expression(&node["object"], LOWEST, 0);
                self.push(")");
                self.body(&node["body"]);
            }
            _ => self.push("\u{0}unsupported\n"),
        }
    }

    fn if_statement(&mut self, node: &Value) {
        self.push("if (");
        self.expression(&node["test"], LOWEST, 0);
        self.push(")");
        let consequent = &node["consequent"];
        let block = ty(consequent) == "BlockStatement";
        self.body(consequent);
        let Some(alternate) = child(node, "alternate") else { return };
        if block {
            self.out.pop();
            self.push(" else");
        } else {
            self.indent();
            self.push("else");
        }
        if ty(alternate) == "IfStatement" {
            self.push(" ");
            self.if_statement(alternate);
        } else {
            self.body(alternate);
        }
    }

    fn declaration(&mut self, node: &Value, flags: u8) {
        self.push(text(node, "kind"));
        self.push(" ");
        for (index, declarator) in list(node, "declarations").iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.pattern(&declarator["id"]);
            if let Some(init) = child(declarator, "init") {
                self.push(" = ");
                self.expression(init, COMMA, flags);
            }
        }
    }

    fn parameters(&mut self, params: &[Value]) {
        self.push("(");
        for (index, param) in params.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.pattern(param);
        }
        self.push(")");
    }

    fn function(&mut self, node: &Value, declaration: bool) {
        if flag(node, "async") {
            self.push("async ");
        }
        self.push("function");
        if flag(node, "generator") {
            self.push("*");
        }
        match child(node, "id") {
            Some(id) => {
                self.push(" ");
                self.push(text(id, "name"));
            }
            None if declaration => {}
            None => {
                if flag(node, "generator") {
                    self.push(" ");
                }
            }
        }
        if child(node, "id").is_none() && !flag(node, "generator") {
        }
        self.parameters(list(node, "params"));
        self.push(" ");
        self.function_body(list(&node["body"], "body"));
    }

    fn function_body(&mut self, nodes: &[Value]) {
        self.function_depth += 1;
        self.block(nodes, true);
        self.function_depth -= 1;
    }

    fn class(&mut self, node: &Value) {
        // The text `toString` should give: the class alone, no registrations.
        let text = if self.register {
            self.register = false;
            let start = self.out.len();
            self.class_text(node, None);
            let text = self.out.split_off(start);
            self.register = true;
            Some(text)
        } else {
            None
        };
        self.class_text(node, text.as_deref());
    }

    fn class_text(&mut self, node: &Value, registered: Option<&str>) {
        self.push("class");
        if let Some(id) = child(node, "id") {
            self.push(" ");
            self.push(text(id, "name"));
        }
        if let Some(superclass) = child(node, "superClass") {
            self.push(" extends ");
            self.expression(superclass, NEW - 1, 0);
        }
        self.push(" {\n");
        self.depth += 1;
        if let Some(text) = registered {
            self.indent();
            self.push("static {\n");
            self.depth += 1;
            self.indent();
            self.push("__srcText(this, ");
            self.push(&serde_json::to_string(text).unwrap_or_default());
            self.push(");\n");
            self.depth -= 1;
            self.indent();
            self.push("}\n");
        }
        for member in list(&node["body"], "body") {
            self.class_member(member);
        }
        self.depth -= 1;
        self.indent();
        self.push("}");
    }

    fn property_key(&mut self, node: &Value) {
        let key = &node["key"];
        if flag(node, "computed") {
            self.push("[");
            self.expression(key, COMMA, 0);
            self.push("]");
            return;
        }
        match ty(key) {
            "Identifier" => self.push(text(key, "name")),
            "PrivateIdentifier" => {
                self.push("#");
                self.push(text(key, "name"));
            }
            "Literal" => match key["value"].as_str() {
                Some(value) if identifier_name(value) => self.push(value),
                Some(value) => self.push(&quoted(value)),
                None => self.expression(key, COMMA, 0),
            },
            _ => self.expression(key, COMMA, 0),
        }
    }

    fn method_head(&mut self, node: &Value, function: &Value) {
        match text(node, "kind") {
            "get" => self.push("get "),
            "set" => self.push("set "),
            _ => {
                if flag(function, "async") {
                    self.push("async");
                    self.push(if flag(function, "generator") { "" } else { " " });
                }
                if flag(function, "generator") {
                    self.push("*");
                    if flag(function, "async") {
                        self.push(" ");
                    }
                }
            }
        }
        self.property_key(node);
        self.parameters(list(function, "params"));
        self.push(" ");
        self.function_body(list(&function["body"], "body"));
    }

    fn class_member(&mut self, member: &Value) {
        self.indent();
        match ty(member) {
            "MethodDefinition" => {
                if flag(member, "static") {
                    self.push("static ");
                }
                self.method_head(member, &member["value"]);
                self.push("\n");
            }
            "PropertyDefinition" | "AccessorProperty" => {
                if flag(member, "static") {
                    self.push("static ");
                }
                if ty(member) == "AccessorProperty" {
                    self.push("accessor ");
                }
                self.property_key(member);
                if let Some(value) = child(member, "value") {
                    self.push(" = ");
                    self.expression(value, COMMA, 0);
                }
                self.push(";\n");
            }
            "StaticBlock" => {
                self.push("static ");
                self.block(list(member, "body"), true);
                self.push("\n");
            }
            _ => self.push("\u{0}unsupported\n"),
        }
    }

    fn pattern(&mut self, node: &Value) {
        match ty(node) {
            "ObjectPattern" => {
                let properties = list(node, "properties");
                let single = self.single_line(node, properties);
                self.open_list("{", properties, single, |printer, property| match ty(property) {
                    "RestElement" => {
                        printer.push("...");
                        printer.pattern(&property["argument"]);
                    }
                    _ => {
                        let value = &property["value"];
                        if flag(property, "shorthand") {
                            printer.pattern(value);
                        } else {
                            printer.property_key(property);
                            printer.push(": ");
                            printer.pattern(value);
                        }
                    }
                });
                self.close_list("}", properties, single);
            }
            "ArrayPattern" => {
                let elements = list(node, "elements");
                let single = self.single_line(node, elements);
                self.open_list("[", elements, single, |printer, element| {
                    if !element.is_null() {
                        printer.pattern(element);
                    }
                });
                self.close_list("]", elements, single);
            }
            "AssignmentPattern" => {
                self.pattern(&node["left"]);
                self.push(" = ");
                self.expression(&node["right"], COMMA, 0);
            }
            "RestElement" => {
                self.push("...");
                self.pattern(&node["argument"]);
            }
            "Identifier" => self.push(text(node, "name")),
            _ => self.expression(node, ASSIGN, 0),
        }
    }

    fn single_line(&self, node: &Value, items: &[Value]) -> bool {
        let (open, close) = (start(node) + 1, end(node).saturating_sub(1));
        let mut at = open;
        for item in items.iter().filter(|item| !item.is_null()) {
            if self.source.get(at..start(item)).is_some_and(|gap| gap.contains('\n')) {
                return false;
            }
            at = end(item);
        }
        !self.source.get(at..close).is_some_and(|gap| gap.contains('\n'))
    }

    fn open_list(&mut self, open: &str, items: &[Value], single: bool, mut item: impl FnMut(&mut Self, &Value)) {
        self.push(open);
        if items.is_empty() {
            return;
        }
        if single {
            if open == "{" {
                self.push(" ");
            }
            for (index, value) in items.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                item(self, value);
            }
        } else {
            self.push("\n");
            self.depth += 1;
            for (index, value) in items.iter().enumerate() {
                if index > 0 {
                    self.push(",\n");
                }
                self.indent();
                item(self, value);
            }
            self.depth -= 1;
            self.push("\n");
        }
    }

    fn close_list(&mut self, close: &str, items: &[Value], single: bool) {
        if !items.is_empty() {
            if single {
                if close == "}" {
                    self.push(" ");
                }
            } else {
                self.indent();
            }
        }
        if close == "]" && items.last().is_some_and(Value::is_null) {
            self.push(",");
        }
        self.push(close);
    }

    fn arguments(&mut self, arguments: &[Value]) {
        self.push("(");
        for (index, argument) in arguments.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.expression(argument, COMMA, 0);
        }
        self.push(")");
    }

    fn wrapped(&mut self, wrap: bool, body: impl FnOnce(&mut Self)) {
        if wrap {
            self.push("(");
        }
        body(self);
        if wrap {
            self.push(")");
        }
    }

    fn operand(&mut self, node: &Value, level: u8, flags: u8) {
        let chain = ty(node) == "ChainExpression";
        self.wrapped(chain, |printer| printer.expression(node, if chain { LOWEST } else { level }, flags));
    }

    fn at_start(&self) -> bool {
        self.out.len() == self.statement_start || self.out.len() == self.arrow_start
    }

    fn expression(&mut self, node: &Value, level: u8, flags: u8) {
        match ty(node) {
            "Identifier" if self.global_value(node, "Infinity") => {
                self.wrapped(level >= MULTIPLY, |printer| printer.push("1 / 0"));
            }
            "Identifier" => self.push(text(node, "name")),
            "PrivateIdentifier" => {
                self.push("#");
                self.push(text(node, "name"));
            }
            "ThisExpression" => self.push("this"),
            "Super" => self.push("super"),
            "Literal" => self.literal(node, level),
            "TemplateLiteral" => self.template(node),
            "TaggedTemplateExpression" => {
                self.operand(&node["tag"], POSTFIX, flags & FORBID_CALL);
                self.template(&node["quasi"]);
            }
            "ArrayExpression" => {
                let elements = list(node, "elements");
                let single = self.single_line(node, elements);
                self.open_list("[", elements, single, |printer, element| {
                    if !element.is_null() {
                        printer.expression(element, COMMA, 0);
                    }
                });
                self.close_list("]", elements, single);
            }
            "ObjectExpression" => {
                let wrap = self.at_start();
                self.wrapped(wrap, |printer| {
                    let properties = list(node, "properties");
                    let single = printer.single_line(node, properties);
                    printer.open_list("{", properties, single, |printer, property| printer.property(property));
                    printer.close_list("}", properties, single);
                });
            }
            "FunctionExpression" => {
                let wrap = self.at_start();
                self.wrapped(wrap, |printer| printer.function(node, false));
            }
            "ClassExpression" => {
                let wrap = self.at_start();
                self.wrapped(wrap, |printer| printer.class(node));
            }
            "ArrowFunctionExpression" => self.wrapped(level >= ASSIGN, |printer| {
                if flag(node, "async") {
                    printer.push("async ");
                }
                printer.parameters(list(node, "params"));
                printer.push(" => ");
                let body = &node["body"];
                if flag(node, "expression") || ty(body) != "BlockStatement" {
                    printer.arrow_start = printer.out.len();
                    // A body that is the expression statement the parser wrapped.
                    let body = if ty(body) == "ExpressionStatement" { &body["expression"] } else { body };
                    printer.expression(body, COMMA, FORBID_IN);
                } else {
                    printer.function_body(list(body, "body"));
                }
            }),
            "SequenceExpression" => self.wrapped(level >= COMMA, |printer| {
                for (index, expression) in list(node, "expressions").iter().enumerate() {
                    if index > 0 {
                        printer.push(", ");
                    }
                    printer.expression(expression, COMMA, flags & FORBID_IN);
                }
            }),
            "ConditionalExpression" => self.wrapped(level >= CONDITIONAL, |printer| {
                printer.expression(&node["test"], CONDITIONAL, flags & FORBID_IN);
                printer.push(" ? ");
                printer.expression(&node["consequent"], COMMA, 0);
                printer.push(" : ");
                printer.expression(&node["alternate"], COMMA, flags & FORBID_IN);
            }),
            "AssignmentExpression" => {
                let left = &node["left"];
                let wrap = level >= ASSIGN || (ty(left) == "ObjectPattern" && self.at_start());
                self.wrapped(wrap, |printer| {
                    let flags = if wrap { flags & !FORBID_IN } else { flags };
                    printer.pattern(left);
                    printer.push(" ");
                    printer.push(text(node, "operator"));
                    printer.push(" ");
                    printer.expression(&node["right"], ASSIGN - 1, flags & FORBID_IN);
                });
            }
            "BinaryExpression" | "LogicalExpression" => self.binary(node, level, flags),
            "UnaryExpression" if text(node, "operator") == "typeof" && (self.global_value(&node["argument"], "undefined") || self.global_value(&node["argument"], "Infinity")) => {
                let kind = if text(&node["argument"], "name") == "undefined" { "\"undefined\"" } else { "\"number\"" };
                self.push(kind);
            }
            "UnaryExpression" if text(node, "operator") == "-" && self.global_value(&node["argument"], "NaN") => self.push("NaN"),
            "UnaryExpression" if text(node, "operator") == "-" && self.global_value(&node["argument"], "Infinity") => {
                self.wrapped(level >= PREFIX, |printer| printer.push("-1 / 0"));
            }
            "UnaryExpression" => self.wrapped(level >= PREFIX, |printer| {
                let operator = text(node, "operator");
                printer.separated(operator);
                if operator.chars().next().is_some_and(char::is_alphabetic) {
                    printer.push(" ");
                }
                printer.expression(&node["argument"], PREFIX - 1, 0);
            }),
            "UpdateExpression" => self.wrapped(level >= if flag(node, "prefix") { PREFIX } else { POSTFIX }, |printer| {
                let operator = text(node, "operator");
                if flag(node, "prefix") {
                    printer.separated(operator);
                    printer.expression(&node["argument"], PREFIX - 1, 0);
                } else {
                    printer.expression(&node["argument"], POSTFIX - 1, 0);
                    printer.push(operator);
                }
            }),
            "AwaitExpression" => self.wrapped(level >= PREFIX, |printer| {
                printer.push("await ");
                printer.expression(&node["argument"], PREFIX - 1, 0);
            }),
            "YieldExpression" => self.wrapped(level >= ASSIGN, |printer| {
                printer.push("yield");
                if flag(node, "delegate") {
                    printer.push("*");
                }
                if let Some(argument) = child(node, "argument") {
                    printer.push(" ");
                    printer.expression(argument, COMMA, 0);
                }
            }),
            "SpreadElement" => {
                self.push("...");
                self.expression(&node["argument"], COMMA, 0);
            }
            "NewExpression" => self.wrapped(level >= CALL, |printer| {
                printer.push("new ");
                printer.operand(&node["callee"], NEW, FORBID_CALL);
                let arguments = list(node, "arguments");
                if !arguments.is_empty() || level >= POSTFIX {
                    printer.arguments(arguments);
                }
            }),
            "CallExpression" => {
                let wrap = level >= NEW || flags & FORBID_CALL != 0;
                self.wrapped(wrap, |printer| {
                    printer.operand(&node["callee"], POSTFIX, 0);
                    if flag(node, "optional") {
                        printer.push("?.");
                    }
                    printer.arguments(list(node, "arguments"));
                });
            }
            "MemberExpression" => {
                self.operand(&node["object"], POSTFIX, flags & FORBID_CALL);
                let object = &node["object"];
                let number_base = ty(object) == "Literal"
                    && object["value"].as_f64().is_some_and(|value| value >= 0.0)
                    && child(object, "regex").is_none()
                    && child(object, "bigint").is_none();
                let computed = flag(node, "computed");
                if number_base && !computed {
                    self.push(" ");
                }
                let optional = flag(node, "optional");
                if computed {
                    self.push(if optional { "?.[" } else { "[" });
                    self.expression(&node["property"], LOWEST, 0);
                    self.push("]");
                } else {
                    self.push(if optional { "?." } else { "." });
                    let property = &node["property"];
                    if ty(property) == "PrivateIdentifier" {
                        self.push("#");
                    }
                    self.push(text(property, "name"));
                }
            }
            "ChainExpression" => self.expression(&node["expression"], level, flags),
            "MetaProperty" => {
                self.push(text(&node["meta"], "name"));
                self.push(".");
                self.push(text(&node["property"], "name"));
            }
            "ImportExpression" => {
                self.push("import(");
                self.expression(&node["source"], COMMA, 0);
                if let Some(options) = child(node, "options") {
                    self.push(", ");
                    self.expression(options, COMMA, 0);
                }
                self.push(")");
            }
            _ => self.push("\u{0}unsupported"),
        }
    }

    fn binary(&mut self, node: &Value, level: u8, flags: u8) {
        let operator = text(node, "operator");
        let own = binary_level(operator);
        let wrap = level >= own || (operator == "in" && flags & FORBID_IN != 0);
        let mut flags = flags;
        if wrap {
            flags &= !FORBID_IN;
        }
        let (left, right) = (&node["left"], &node["right"]);
        let (mut left_level, mut right_level) = (own - 1, own - 1);
        if operator == "**" {
            left_level = own;
        } else {
            right_level = own;
        }
        let mixes = |other: &Value, ops: &[&str]| ty(other) == "LogicalExpression" && ops.contains(&text(other, "operator"));
        if operator == "??" {
            if mixes(left, &["||", "&&"]) {
                left_level = PREFIX;
            }
            if mixes(right, &["||", "&&"]) {
                right_level = PREFIX;
            }
        } else if operator == "||" || operator == "&&" {
            if mixes(left, &["??"]) {
                left_level = PREFIX;
            }
            if mixes(right, &["??"]) {
                right_level = PREFIX;
            }
        }
        if operator == "**" && matches!(ty(left), "UnaryExpression" | "AwaitExpression") {
            left_level = CALL;
        }
        self.wrapped(wrap, |printer| {
            printer.expression(left, left_level, flags & FORBID_IN);
            printer.push(" ");
            printer.push(operator);
            printer.push(" ");
            printer.expression(right, right_level, flags & FORBID_IN);
        });
    }

    fn property(&mut self, property: &Value) {
        if ty(property) == "SpreadElement" {
            self.push("...");
            self.expression(&property["argument"], COMMA, 0);
            return;
        }
        let kind = text(property, "kind");
        if kind == "get" || kind == "set" || flag(property, "method") {
            let function = property["value"].clone();
            let head = if kind == "init" { serde_json::json!({"kind": "method", "key": property["key"], "computed": property["computed"]}) } else { property.clone() };
            self.method_head(&head, &function);
            return;
        }
        if flag(property, "shorthand") {
            let value = &property["value"];
            if ty(value) == "AssignmentPattern" {
                self.pattern(value);
            } else if self.global_value(value, "undefined") || self.global_value(value, "Infinity") {
                self.property_key(property);
                self.push(": ");
                self.expression(value, COMMA, 0);
            } else {
                self.property_key(property);
            }
            return;
        }
        self.property_key(property);
        self.push(": ");
        self.expression(&property["value"], COMMA, 0);
    }

    fn literal(&mut self, node: &Value, level: u8) {
        if let Some(regex) = node.get("regex").filter(|regex| !regex.is_null()) {
            self.push("/");
            self.push(text(regex, "pattern"));
            self.push("/");
            self.push(text(regex, "flags"));
            return;
        }
        if node.get("bigint").is_some_and(|bigint| !bigint.is_null()) {
            self.push(text(node, "raw"));
            return;
        }
        match &node["value"] {
            Value::Null => self.push("null"),
            Value::Bool(value) => self.push(if *value { "true" } else { "false" }),
            Value::String(value) => {
                let printed = quoted(value);
                self.push(&printed);
            }
            Value::Number(value) => {
                let printed = number(value.as_f64().unwrap_or(0.0));
                // `-1` as the base of `**`, and a number a property reads from.
                let negative = printed.starts_with('-');
                self.wrapped(negative && level >= PREFIX, |printer| printer.push(&printed));
            }
            _ => self.push(text(node, "raw")),
        }
    }

    fn template(&mut self, node: &Value) {
        self.push("`");
        let quasis = list(node, "quasis");
        let expressions = list(node, "expressions");
        for (index, quasi) in quasis.iter().enumerate() {
            self.push(text(&quasi["value"], "raw"));
            if let Some(expression) = expressions.get(index) {
                self.push("${");
                self.expression(expression, LOWEST, 0);
                self.push("}");
            }
        }
        self.push("`");
    }
}

fn estree(source: &str) -> Option<Value> {
    let allocator = Allocator::default();
    let options = ParseOptions { preserve_parens: false, allow_return_outside_function: true, ..Default::default() };
    let parsed = Parser::new(&allocator, source, SourceType::script()).with_options(options).parse();
    if !parsed.diagnostics.is_empty() {
        return None;
    }
    serde_json::from_str(&parsed.program.to_estree_json(false, false)).ok()
}

fn shape(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let named = |node: &Value, name: &str| ty(node) == "Identifier" && text(node, "name") == name;
            let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
            let operator = map.get("operator").and_then(Value::as_str).unwrap_or("");
            let argument = map.get("argument").cloned().unwrap_or(Value::Null);
            let is_one_over_zero = |node: &Value| {
                ty(node) == "BinaryExpression"
                    && text(node, "operator") == "/"
                    && node["left"]["value"].as_f64() == Some(1.0)
                    && node["right"]["value"].as_f64() == Some(0.0)
            };
            if is_one_over_zero(value) {
                return serde_json::json!({"type": "Identifier", "name": "Infinity"});
            }
            if kind == "BinaryExpression"
                && operator == "/"
                && ty(&map["left"]) == "UnaryExpression"
                && text(&map["left"], "operator") == "-"
                && map["left"]["argument"]["value"].as_f64() == Some(1.0)
                && map["right"]["value"].as_f64() == Some(0.0)
            {
                return serde_json::json!({"type": "UnaryExpression", "operator": "-", "prefix": true, "argument": {"type": "Identifier", "name": "Infinity"}});
            }
            if kind == "UnaryExpression" && operator == "typeof" {
                for (name, spelled) in [("undefined", "undefined"), ("Infinity", "number")] {
                    if named(&argument, name) {
                        return serde_json::json!({"type": "Literal", "value": spelled});
                    }
                }
            }
            if kind == "UnaryExpression" && operator == "-" && named(&argument, "NaN") {
                return argument;
            }
            let mut out: serde_json::Map<String, Value> = map
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "start" | "end" | "raw" | "directive" | "range" | "shorthand"))
                .map(|(key, entry)| (key.clone(), shape(entry)))
                .collect();
            if kind == "ReturnStatement" && named(&argument, "undefined") {
                out.insert("argument".to_owned(), Value::Null);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().filter(|item| ty(item) != "EmptyStatement").map(shape).collect()),
        other => other.clone(),
    }
}

fn declares_global_value(value: &Value) -> bool {
    fn binding(node: &Value) -> bool {
        match ty(node) {
            "Identifier" => matches!(text(node, "name"), "undefined" | "Infinity" | "NaN"),
            "AssignmentPattern" => binding(&node["left"]),
            "RestElement" => binding(&node["argument"]),
            "ArrayPattern" => list(node, "elements").iter().any(binding),
            "ObjectPattern" => list(node, "properties").iter().any(|p| binding(if ty(p) == "RestElement" { p } else { &p["value"] })),
            _ => false,
        }
    }
    match value {
        Value::Object(map) => {
            let declares = match ty(value) {
                "VariableDeclarator" => binding(&value["id"]),
                "FunctionDeclaration" | "FunctionExpression" | "ArrowFunctionExpression" => {
                    list(value, "params").iter().any(binding) || child(value, "id").is_some_and(binding)
                }
                "ClassDeclaration" | "ClassExpression" => child(value, "id").is_some_and(binding),
                "CatchClause" => child(value, "param").is_some_and(binding),
                _ => false,
            };
            declares || map.values().any(declares_global_value)
        }
        Value::Array(items) => items.iter().any(declares_global_value),
        _ => false,
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn render_program(source: &str) -> Result<String, &'static str> {
    let tree = estree(source).ok_or("unparsed")?;
    let mut printer = Printer::new(source);
    // The REPL's own wrapper is a function this rule does not count.
    printer.function_depth = -1;
    printer.rebound = declares_global_value(&tree);
    printer.statements(list(&tree, "body"));
    let printed = printer.out;
    if printed.contains('\u{0}') {
        return Err("unsupported");
    }
    let again = estree(&printed).ok_or("changed")?;
    if shape(&tree) == shape(&again) { Ok(printed) } else { Err("changed") }
}

const WRAPPER_START: &str = "(async()=>{\n";
const WRAPPER_END: &str = "\n})";

fn body_of(text: &str) -> Option<(String, Value)> {
    let wrapped = format!("{WRAPPER_START}{text}{WRAPPER_END}");
    let tree = estree(&wrapped)?;
    let body = tree["body"].get(0)?["expression"]["body"].clone();
    (ty(&body) == "BlockStatement").then_some((wrapped, body))
}

pub struct Printed {
    pub text: String,
    pub registering: String,
}

pub fn print_statement(text: &str, depth: usize) -> Option<Printed> {
    let (wrapped, body) = body_of(text)?;
    let render = |register: bool| {
        let mut printer = Printer::new(&wrapped);
        printer.rebound = declares_global_value(&body);
        printer.register = register;
        printer.depth = depth;
        printer.statements(list(&body, "body"));
        printer.out
    };
    let printed = render(false);
    if printed.contains('\u{0}') {
        return None;
    }
    let (_, again) = body_of(&printed)?;
    if shape(&body) != shape(&again) {
        return None;
    }
    let registering = render(true);
    let registering = if body_of(&registering).is_some() { registering } else { printed.clone() };
    Some(Printed {
        text: printed.trim_end_matches('\n').to_owned(),
        registering: registering.trim_end_matches('\n').to_owned(),
    })
}
