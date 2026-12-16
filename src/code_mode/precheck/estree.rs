use std::collections::{HashMap, HashSet};

use oxc_allocator::Allocator;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;
use serde_json::Value;

const PREFIX: &str = "(async()=>{\n";

pub(super) type Node<'a> = &'a Value;

pub(super) fn ty(node: &Value) -> &str {
    node["type"].as_str().unwrap_or("")
}

pub(super) fn start(node: &Value) -> usize {
    node["start"].as_u64().unwrap_or(0) as usize
}

pub(super) fn end(node: &Value) -> usize {
    node["end"].as_u64().unwrap_or(0) as usize
}

pub(super) fn field<'a>(node: &'a Value, name: &str) -> Option<&'a Value> {
    node.get(name).filter(|v| !v.is_null())
}

pub(super) fn items<'a>(node: &'a Value, name: &str) -> &'a [Value] {
    node.get(name).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

pub(super) fn flag(node: &Value, name: &str) -> bool {
    node.get(name).and_then(Value::as_bool).unwrap_or(false)
}

pub(super) fn name(node: &Value) -> &str {
    node["name"].as_str().unwrap_or("")
}

pub(super) fn same(a: &Value, b: &Value) -> bool {
    std::ptr::eq(a, b)
}

pub(super) fn is_function(node: &Value) -> bool {
    node.get("params").is_some()
}

fn shift(value: &mut Value, by: u64) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                if (key == "start" || key == "end") && entry.is_u64() {
                    *entry = Value::from(entry.as_u64().unwrap_or(0).saturating_sub(by));
                } else {
                    shift(entry, by);
                }
            }
        }
        Value::Array(list) => list.iter_mut().for_each(|entry| shift(entry, by)),
        _ => {}
    }
}

fn estree(source: &str, return_outside: bool) -> Option<Value> {
    let allocator = Allocator::default();
    let options = ParseOptions { preserve_parens: false, allow_return_outside_function: return_outside, ..Default::default() };
    let parsed = Parser::new(&allocator, source, SourceType::script()).with_options(options).parse();
    if !parsed.diagnostics.is_empty() || parsed.program.body.is_empty() && !source.trim().is_empty() {
        return None;
    }
    serde_json::from_str(&parsed.program.to_estree_json(false, false)).ok()
}

pub(super) fn parse_script(source: &str) -> Option<Value> {
    estree(source, true)
}

pub(super) fn parse_submission(source: &str) -> Option<Value> {
    let wrapped = format!("{PREFIX}{source}\n}})");
    let mut program = estree(&wrapped, false)?;
    let arrow = program.get_mut("body")?.get_mut(0)?.get_mut("expression")?;
    let mut body = arrow.get_mut("body")?.get_mut("body")?.take();
    shift(&mut body, PREFIX.len() as u64);
    Some(serde_json::json!({ "type": "Program", "body": body, "start": 0, "end": source.len() }))
}

struct Walker<'a, F> {
    ancestors: Vec<Node<'a>>,
    visit: F,
}

impl<'a, F: FnMut(Node<'a>, &[Node<'a>], bool)> Walker<'a, F> {
    fn all(&mut self, nodes: &'a [Value], pattern: bool) {
        for node in nodes {
            self.one(Some(node), pattern);
        }
    }

    fn one(&mut self, node: Option<Node<'a>>, pattern: bool) {
        let Some(node) = node.filter(|n| !n.is_null()) else { return };
        self.ancestors.push(node);
        let f = |k: &str| field(node, k);
        match ty(node) {
            "AwaitExpression" | "UnaryExpression" | "UpdateExpression" | "YieldExpression" | "SpreadElement"
            | "RestElement" | "ReturnStatement" | "ThrowStatement" => {
                self.one(f("argument"), ty(node) == "RestElement");
            }
            "ChainExpression" | "ExpressionStatement" => self.one(f("expression"), false),
            "BinaryExpression" | "LogicalExpression" => {
                self.one(f("left"), false);
                self.one(f("right"), false);
            }
            "AssignmentExpression" | "AssignmentPattern" => {
                self.one(f("left"), true);
                self.one(f("right"), false);
            }
            "MemberExpression" => {
                self.one(f("object"), false);
                if flag(node, "computed") {
                    self.one(f("property"), false);
                }
            }
            "CallExpression" | "NewExpression" => {
                self.one(f("callee"), false);
                self.all(items(node, "arguments"), false);
            }
            "ConditionalExpression" | "IfStatement" => {
                self.one(f("test"), false);
                self.one(f("consequent"), false);
                self.one(f("alternate"), false);
            }
            "ArrayExpression" | "ArrayPattern" => {
                let is_pattern = ty(node) == "ArrayPattern";
                for element in items(node, "elements") {
                    self.one(Some(element), is_pattern);
                }
            }
            "ObjectExpression" => self.all(items(node, "properties"), false),
            "ObjectPattern" => {
                for property in items(node, "properties") {
                    if ty(property) == "RestElement" {
                        self.one(field(property, "argument"), true);
                    } else {
                        if flag(property, "computed") {
                            self.one(field(property, "key"), false);
                        }
                        self.one(field(property, "value"), true);
                    }
                }
            }
            "Property" | "PropertyDefinition" | "MethodDefinition" => {
                if flag(node, "computed") {
                    self.one(f("key"), false);
                }
                self.one(f("value"), false);
            }
            "SequenceExpression" => self.all(items(node, "expressions"), false),
            "TemplateLiteral" => {
                self.all(items(node, "quasis"), false);
                self.all(items(node, "expressions"), false);
            }
            "TaggedTemplateExpression" => {
                self.one(f("tag"), false);
                self.one(f("quasi"), false);
            }
            "ArrowFunctionExpression" | "FunctionExpression" | "FunctionDeclaration" => {
                self.one(f("id"), true);
                self.all(items(node, "params"), true);
                self.one(f("body"), false);
            }
            "ClassExpression" | "ClassDeclaration" => {
                self.one(f("id"), true);
                self.one(f("superClass"), false);
                self.one(f("body"), false);
            }
            "Program" | "BlockStatement" | "StaticBlock" | "ClassBody" => self.all(items(node, "body"), false),
            "VariableDeclaration" => self.all(items(node, "declarations"), false),
            "VariableDeclarator" => {
                self.one(f("id"), true);
                self.one(f("init"), false);
            }
            "LabeledStatement" => self.one(f("body"), false),
            "WithStatement" => {
                self.one(f("object"), false);
                self.one(f("body"), false);
            }
            "WhileStatement" | "DoWhileStatement" => {
                self.one(f("test"), false);
                self.one(f("body"), false);
            }
            "ForStatement" => {
                self.one(f("init"), false);
                self.one(f("test"), false);
                self.one(f("update"), false);
                self.one(f("body"), false);
            }
            "ForInStatement" | "ForOfStatement" => {
                self.one(f("left"), false);
                self.one(f("right"), false);
                self.one(f("body"), false);
            }
            "SwitchStatement" => {
                self.one(f("discriminant"), false);
                self.all(items(node, "cases"), false);
            }
            "SwitchCase" => {
                self.one(f("test"), false);
                self.all(items(node, "consequent"), false);
            }
            "TryStatement" => {
                self.one(f("block"), false);
                self.one(f("handler"), false);
                self.one(f("finalizer"), false);
            }
            "CatchClause" => {
                self.one(f("param"), true);
                self.one(f("body"), false);
            }
            "ImportExpression" => {
                self.one(f("source"), false);
                self.one(f("options"), false);
            }
            _ => {}
        }
        (self.visit)(node, &self.ancestors, pattern);
        self.ancestors.pop();
    }
}

pub(super) fn full<'a>(root: Node<'a>, visit: impl FnMut(Node<'a>, &[Node<'a>], bool)) {
    Walker { ancestors: Vec::new(), visit }.one(Some(root), false);
}

pub(super) fn kind<'a>(node: Node<'a>, pattern: bool) -> &'a str {
    if pattern && ty(node) == "Identifier" { "VariablePattern" } else { ty(node) }
}

pub(super) fn pattern_names(node: &Value, names: &mut Vec<String>, members: &mut Option<&mut Vec<String>>) {
    match ty(node) {
        "Identifier" => names.push(name(node).to_owned()),
        "MemberExpression" => {
            let (Some(object), Some(property)) = (field(node, "object"), field(node, "property")) else { return };
            if ty(object) != "Identifier" || name(object) != "globalThis" {
                return;
            }
            let Some(members) = members.as_deref_mut() else { return };
            if !flag(node, "computed") && ty(property) == "Identifier" {
                members.push(name(property).to_owned());
            } else if ty(property) == "Literal" {
                if let Some(text) = property["value"].as_str() {
                    members.push(text.to_owned());
                }
            }
        }
        "ArrayPattern" => {
            for element in items(node, "elements") {
                if !element.is_null() {
                    pattern_names(element, names, members);
                }
            }
        }
        "ObjectPattern" => {
            for property in items(node, "properties") {
                let target = if ty(property) == "RestElement" { field(property, "argument") } else { field(property, "value") };
                if let Some(target) = target {
                    pattern_names(target, names, members);
                }
            }
        }
        "AssignmentPattern" => {
            if let Some(left) = field(node, "left") {
                pattern_names(left, names, members);
            }
        }
        "RestElement" => {
            if let Some(argument) = field(node, "argument") {
                pattern_names(argument, names, members);
            }
        }
        _ => {}
    }
}

pub(super) fn names_of(node: &Value) -> Vec<String> {
    let mut names = Vec::new();
    pattern_names(node, &mut names, &mut None);
    names
}

pub(super) fn is_function_like(node: &Value) -> bool {
    matches!(ty(node), "FunctionDeclaration" | "FunctionExpression" | "ArrowFunctionExpression")
}

pub(super) fn scope_of<'a>(ancestors: &[Node<'a>]) -> Option<Node<'a>> {
    ancestors[..ancestors.len().saturating_sub(1)]
        .iter()
        .rev()
        .find(|n| is_function_like(n) || matches!(ty(n), "StaticBlock" | "Program"))
        .copied()
}

#[derive(Default)]
pub(super) struct Scopes {
    map: HashMap<*const Value, HashSet<String>>,
}

impl Scopes {
    pub fn build(root: Node<'_>) -> Scopes {
        let mut scopes = Scopes::default();
        full(root, |node, ancestors, _| {
            let parent = ancestors.len().checked_sub(2).map(|i| ancestors[i]);
            match ty(node) {
                "VariableDeclaration" => {
                    let holder = if node["kind"] == "var" {
                        scope_of(ancestors)
                    } else if parent.is_some_and(|p| ty(p) == "SwitchCase") {
                        ancestors.len().checked_sub(3).map(|i| ancestors[i])
                    } else {
                        parent
                    };
                    if let Some(holder) = holder {
                        for declarator in items(node, "declarations") {
                            if let Some(id) = field(declarator, "id") {
                                scopes.entry(holder).extend(names_of(id));
                            }
                        }
                    }
                }
                "FunctionDeclaration" | "FunctionExpression" | "ArrowFunctionExpression" => {
                    for param in items(node, "params") {
                        scopes.entry(node).extend(names_of(param));
                    }
                    if let Some(id) = field(node, "id") {
                        let holder = if ty(node) == "FunctionDeclaration" { parent } else { Some(node) };
                        if let Some(holder) = holder {
                            scopes.entry(holder).insert(name(id).to_owned());
                        }
                    }
                }
                "ClassDeclaration" | "ClassExpression" => {
                    if let Some(id) = field(node, "id") {
                        let holder = if ty(node) == "ClassDeclaration" { parent } else { Some(node) };
                        if let Some(holder) = holder {
                            scopes.entry(holder).insert(name(id).to_owned());
                        }
                    }
                }
                "CatchClause" => {
                    if let Some(param) = field(node, "param") {
                        scopes.entry(node).extend(names_of(param));
                    }
                }
                _ => {}
            }
        });
        scopes
    }

    pub fn entry(&mut self, node: Node<'_>) -> &mut HashSet<String> {
        self.map.entry(node as *const Value).or_default()
    }

    pub fn get(&self, node: Node<'_>) -> Option<&HashSet<String>> {
        self.map.get(&(node as *const Value))
    }

    pub fn iter(&self) -> impl Iterator<Item = (*const Value, &HashSet<String>)> {
        self.map.iter().map(|(k, v)| (*k, v))
    }
}

pub(super) fn skip_trivia(source: &str, mut from: usize) -> usize {
    loop {
        let rest = &source[from.min(source.len())..];
        let trimmed = rest.trim_start();
        from += rest.len() - trimmed.len();
        if trimmed.starts_with("//") {
            from += trimmed.find('\n').unwrap_or(trimmed.len());
        } else if let Some(body) = trimmed.strip_prefix("/*") {
            from += 2 + body.find("*/").map_or(body.len(), |i| i + 2);
        } else {
            return from;
        }
    }
}
