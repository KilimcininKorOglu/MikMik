use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;
use serde_json::Value;

const ENGINE_CREATE: &str = "engine.create";
const PLUGIN_NOUN: &str = "plugin";
const VALUE_NAMES: [&str; 3] = ["undefined", "NaN", "Infinity"];
const PLUGIN_READS: [&str; 2] = ["name", "root"];
const NEXT_READS: [&str; 6] = ["budget", "event", "is", "origin", "signal", "trace"];
const WRITING_METHODS: [&str; 9] = ["copyWithin", "fill", "pop", "push", "reverse", "shift", "sort", "splice", "unshift"];
const STACK: usize = 256 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Withheld {
    Everything,
    Nouns(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Form {
    pub added: Vec<String>,
    pub added_unless_there: Vec<String>,
    pub refused: Vec<String>,
    pub withheld: Withheld,
    pub streams: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Outside {
    pub file: PathBuf,
    pub line: Option<usize>,
    pub excerpt: Option<String>,
    pub part: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum EngineForm {
    InForm(Form),
    Outside(Outside),
}

type Refused = Box<Outside>;
type Checked<T> = Result<T, Refused>;

fn ty(node: &Value) -> &str {
    node["type"].as_str().unwrap_or("")
}

fn start(node: &Value) -> usize {
    node["start"].as_u64().unwrap_or(0) as usize
}

fn end(node: &Value) -> usize {
    node["end"].as_u64().unwrap_or(0) as usize
}

fn field<'a>(node: &'a Value, name: &str) -> Option<&'a Value> {
    node.get(name).filter(|value| value.is_object())
}

fn items<'a>(node: &'a Value, name: &str) -> &'a [Value] {
    node.get(name).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn flag(node: &Value, name: &str) -> bool {
    node.get(name).and_then(Value::as_bool).unwrap_or(false)
}

fn name(node: &Value) -> &str {
    node["name"].as_str().unwrap_or("")
}

fn same(a: &Value, b: &Value) -> bool {
    std::ptr::eq(a, b)
}

fn same_opt(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same(a, b),
        _ => false,
    }
}

fn is_identifier_named(node: Option<&Value>, spelled: &str) -> bool {
    node.is_some_and(|node| ty(node) == "Identifier" && name(node) == spelled)
}

fn is_node(value: &Value) -> bool {
    value.get("type").is_some_and(Value::is_string)
}

fn is_function(node: &Value) -> bool {
    matches!(ty(node), "FunctionDeclaration" | "FunctionExpression" | "ArrowFunctionExpression")
}

fn walk<'a>(root: &'a Value, skip: &dyn Fn(&'a Value) -> bool, visit: &mut dyn FnMut(&'a Value, Option<&'a Value>, Option<&'a Value>)) {
    let mut stack: Vec<(&'a Value, Option<&'a Value>, Option<&'a Value>)> = vec![(root, None, None)];
    while let Some((node, parent, grandparent)) = stack.pop() {
        visit(node, parent, grandparent);
        if skip(node) {
            continue;
        }
        let Some(object) = node.as_object() else { continue };
        for (key, value) in object.iter().rev() {
            if key == "type" || key == "start" || key == "end" {
                continue;
            }
            match value {
                Value::Array(list) => {
                    for item in list.iter().rev().filter(|item| is_node(item)) {
                        stack.push((item, Some(node), parent));
                    }
                }
                value if is_node(value) => stack.push((value, Some(node), parent)),
                _ => {}
            }
        }
    }
}

fn declares(node: &Value, parent: Option<&Value>, grandparent: Option<&Value>) -> bool {
    let Some(parent) = parent else { return false };
    let is = |key: &str| field(parent, key).is_some_and(|child| same(child, node));
    let listed = |key: &str| items(parent, key).iter().any(|child| same(child, node));
    match ty(parent) {
        "VariableDeclarator" | "ClassDeclaration" | "ClassExpression" => is("id"),
        "FunctionDeclaration" | "FunctionExpression" => is("id") || listed("params"),
        "ArrowFunctionExpression" => listed("params"),
        "CatchClause" => is("param"),
        "AssignmentPattern" => is("left"),
        "RestElement" => is("argument"),
        "ArrayPattern" => listed("elements"),
        "Property" => is("value") && grandparent.is_some_and(|grandparent| ty(grandparent) == "ObjectPattern"),
        "ImportSpecifier" | "ImportDefaultSpecifier" | "ImportNamespaceSpecifier" => is("local"),
        _ => false,
    }
}

fn uses(node: &Value, parent: Option<&Value>, grandparent: Option<&Value>) -> bool {
    if declares(node, parent, grandparent) {
        return false;
    }
    let Some(parent) = parent else { return true };
    let is = |key: &str| field(parent, key).is_some_and(|child| same(child, node));
    if ty(parent) == "MemberExpression" && is("property") && !flag(parent, "computed") {
        return false;
    }
    if matches!(ty(parent), "Property" | "PropertyDefinition" | "MethodDefinition") && is("key") && !flag(parent, "computed") {
        return false;
    }
    !matches!(ty(parent), "LabeledStatement" | "BreakStatement" | "ContinueStatement" | "ExportSpecifier" | "ImportSpecifier"
        | "ImportDefaultSpecifier" | "ImportNamespaceSpecifier" | "MetaProperty" | "ExportAllDeclaration" | "ImportAttribute")
}

fn declarations<'a>(root: &'a Value, spelled: &str) -> Vec<&'a Value> {
    let mut found = Vec::new();
    walk(root, &|_| false, &mut |node, parent, grandparent| {
        if ty(node) == "Identifier" && name(node) == spelled && declares(node, parent, grandparent) {
            found.push(node);
        }
    });
    found
}

fn references<'a>(root: &'a Value, spelled: &str, own: bool) -> Vec<&'a Value> {
    let mut found = Vec::new();
    let skip = |node: &'a Value| own && !same(node, root) && matches!(ty(node), "FunctionExpression" | "FunctionDeclaration");
    walk(root, &skip, &mut |node, parent, grandparent| {
        if ty(node) == "Identifier" && name(node) == spelled && uses(node, parent, grandparent) {
            found.push(node);
        }
    });
    found
}

fn bound<'a>(pattern: &'a Value, out: &mut Vec<&'a Value>) {
    match ty(pattern) {
        "Identifier" => out.push(pattern),
        "ArrayPattern" => items(pattern, "elements").iter().for_each(|element| bound(element, out)),
        "ObjectPattern" => items(pattern, "properties").iter().for_each(|property| {
            bound(if ty(property) == "Property" { &property["value"] } else { property }, out)
        }),
        "AssignmentPattern" => bound(&pattern["left"], out),
        "RestElement" => bound(&pattern["argument"], out),
        _ => {}
    }
}

struct Scanned {
    path: PathBuf,
    text: String,
    compiled: bool,
    program: Value,
}

impl Scanned {
    fn refuse(&self, node: Option<&Value>, part: impl Into<String>) -> Refused {
        let line = node.map(|node| crate::hooks_module_depth::line_of(&self.text, start(node)));
        let excerpt = match line {
            Some(line) if self.compiled => Some(crate::hooks_module_depth::excerpt(self.text.split('\n').nth(line - 1).unwrap_or_default())),
            _ => None,
        };
        Box::new(Outside { file: self.path.clone(), line, excerpt, part: part.into() })
    }
}

struct Linked<'a> {
    scanned: &'a Scanned,
    parents: HashMap<*const Value, &'a Value>,
    functions: HashMap<String, &'a Value>,
    assigned: HashSet<String>,
    imports: HashMap<String, (String, Option<String>)>,
}

impl<'a> Linked<'a> {
    fn new(scanned: &'a Scanned) -> Self {
        let program = &scanned.program;
        let mut parents = HashMap::new();
        let mut assigned = Vec::new();
        walk(program, &|_| false, &mut |node, parent, _| {
            if let Some(parent) = parent {
                parents.insert(node as *const Value, parent);
            }
            match ty(node) {
                "AssignmentExpression" | "ForInStatement" | "ForOfStatement" => bound(&node["left"], &mut assigned),
                "UpdateExpression" => bound(&node["argument"], &mut assigned),
                _ => {}
            }
        });
        let mut functions = HashMap::new();
        let mut take = |statement: &'a Value| {
            if ty(statement) == "FunctionDeclaration" {
                if let Some(id) = field(statement, "id") {
                    functions.insert(name(id).to_string(), statement);
                }
            } else if ty(statement) == "VariableDeclaration" && statement["kind"] == "const" {
                for declarator in items(statement, "declarations") {
                    let id = &declarator["id"];
                    if let Some(init) = field(declarator, "init").filter(|init| matches!(ty(init), "FunctionExpression" | "ArrowFunctionExpression")) {
                        if ty(id) == "Identifier" {
                            functions.insert(name(id).to_string(), init);
                        }
                    }
                }
            }
        };
        for statement in items(program, "body") {
            take(statement);
            if matches!(ty(statement), "ExportNamedDeclaration" | "ExportDefaultDeclaration") {
                if let Some(declaration) = field(statement, "declaration") {
                    take(declaration);
                }
            }
        }
        let mut imports = HashMap::new();
        for statement in items(program, "body").iter().filter(|statement| ty(statement) == "ImportDeclaration") {
            let specifier = statement["source"]["value"].as_str().unwrap_or_default().to_string();
            for spec in items(statement, "specifiers") {
                let imported = match ty(spec) {
                    "ImportSpecifier" => Some(export_name(&spec["imported"])),
                    "ImportDefaultSpecifier" => Some("default".to_string()),
                    _ => None,
                };
                imports.insert(name(&spec["local"]).to_string(), (specifier.clone(), imported));
            }
        }
        Self { scanned, parents, functions, assigned: assigned.into_iter().map(|id| name(id).to_string()).collect(), imports }
    }

    fn parent_of(&self, node: &Value) -> Option<&'a Value> {
        self.parents.get(&(node as *const Value)).copied()
    }

    fn refuse(&self, node: Option<&Value>, part: impl Into<String>) -> Refused {
        self.scanned.refuse(node, part)
    }

    fn ancestor(&self, node: &Value, test: impl Fn(&'a Value, &Value) -> bool) -> Option<&'a Value> {
        let mut child = node;
        let mut at = self.parent_of(node);
        while let Some(parent) = at {
            if test(parent, child) {
                return Some(parent);
            }
            child = parent;
            at = self.parent_of(parent);
        }
        None
    }

    fn scope_of(&self, declared: &Value) -> Option<Option<&'a Value>> {
        let lexical = |node: &Value| self.ancestor(node, |scope, _| matches!(ty(scope),
            "Program" | "FunctionDeclaration" | "FunctionExpression" | "ArrowFunctionExpression" | "StaticBlock" | "BlockStatement"
            | "SwitchStatement" | "ForStatement" | "ForInStatement" | "ForOfStatement"));
        let var = |node: &Value| self.ancestor(node, |scope, _| match ty(scope) {
            "Program" | "StaticBlock" => true,
            "BlockStatement" => self.parent_of(scope).is_some_and(is_function),
            _ => is_function(scope),
        });
        let declarer = self.ancestor(declared, |node, _| !matches!(ty(node), "Property" | "ObjectPattern" | "ArrayPattern" | "RestElement" | "AssignmentPattern"));
        let Some(declarer) = declarer else { return Some(None) };
        Some(match ty(declarer) {
            "VariableDeclarator" => {
                let kind = self.parent_of(declarer).map(|declaration| declaration["kind"].as_str().unwrap_or_default().to_string());
                if kind.as_deref().is_some_and(|kind| kind != "var") { lexical(declarer) } else { var(declarer) }
            }
            "FunctionDeclaration" | "ClassDeclaration" => {
                if field(declarer, "id").is_some_and(|id| same(id, declared)) { lexical(declarer) } else { Some(declarer) }
            }
            "FunctionExpression" | "ArrowFunctionExpression" | "ClassExpression" | "CatchClause" => Some(declarer),
            "ImportSpecifier" | "ImportDefaultSpecifier" | "ImportNamespaceSpecifier" => var(declarer),
            "AssignmentExpression" | "ForInStatement" | "ForOfStatement" => return None,
            _ => None,
        })
    }

    fn shadow_of(&self, use_: &'a Value) -> Option<&'a Value> {
        let spelled = name(use_);
        if self.parent_of(use_).is_none() {
            return Some(use_);
        }
        let mut by_scope: Vec<(Option<&'a Value>, &'a Value)> = Vec::new();
        for declared in declarations(&self.scanned.program, spelled) {
            let Some(scope) = self.scope_of(declared) else { continue };
            if scope.is_some_and(|scope| ty(scope) == "Program") {
                continue;
            }
            match by_scope.iter_mut().find(|entry| match (entry.0, scope) {
                (Some(seen), Some(scope)) => same(seen, scope),
                (None, None) => true,
                _ => false,
            }) {
                Some(entry) => entry.1 = declared,
                None => by_scope.push((scope, declared)),
            }
        }
        if let Some(&(_, unplaced)) = by_scope.iter().find(|entry| entry.0.is_none()) {
            return Some(unplaced);
        }
        let at = start(use_);
        let keyed = |node: &Value| by_scope.iter().any(|entry| entry.0.is_some_and(|scope| same(scope, node)));
        let mut innermost: Option<(usize, &'a Value)> = None;
        for &(scope, declared) in &by_scope {
            let Some(scope) = scope else { continue };
            let spans: Vec<(usize, usize)> = if ty(scope) == "SwitchStatement" {
                let discriminant = &scope["discriminant"];
                vec![(start(scope), start(discriminant)), (end(discriminant), end(scope))]
            } else {
                let owner = self.parent_of(scope).filter(|parent| ty(scope) == "BlockStatement" && is_function(parent) && !keyed(parent));
                let spanned = owner.unwrap_or(scope);
                vec![(start(spanned), end(spanned))]
            };
            for (from, to) in spans {
                if from <= at && at < to && innermost.is_none_or(|(width, _)| to - from < width) {
                    innermost = Some((to - from, declared));
                }
            }
        }
        innermost.map(|(_, declared)| declared)
    }

    fn top_level_function(&self, use_: &'a Value, what: &str) -> Checked<Option<&'a Value>> {
        let spelled = name(use_);
        let Some(function) = self.functions.get(spelled).copied() else { return Ok(None) };
        if self.assigned.contains(spelled) {
            return Err(self.refuse(Some(use_), format!("{what} \"{spelled}\" is assigned to elsewhere")));
        }
        if let Some(shadow) = self.shadow_of(use_) {
            return Err(self.refuse(Some(shadow), format!(
                "{what} \"{spelled}\" is declared more than once in this file: this declaration hides the top-level function where it is used"
            )));
        }
        Ok(Some(function))
    }
}

fn export_name(node: &Value) -> String {
    match ty(node) {
        "Identifier" => name(node).to_string(),
        "Literal" => node["value"].as_str().map_or_else(|| node["value"].to_string(), str::to_string),
        _ => String::new(),
    }
}

struct Module<'a> {
    files: Vec<Linked<'a>>,
    links: Vec<HashMap<String, usize>>,
}

impl<'a> Module<'a> {
    fn named(&self, plugin: &str, file: usize, use_: &'a Value, what: &str) -> Checked<(&'a Value, usize)> {
        let linked = &self.files[file];
        if let Some(function) = linked.top_level_function(use_, what)? {
            return Ok((function, file));
        }
        let spelled = name(use_);
        let Some((specifier, imported)) = linked.imports.get(spelled) else {
            return Err(linked.refuse(Some(use_), format!(
                "{what} \"{spelled}\" is not a function declared at the top of this file (a function declaration, or a const bound to a function), nor imported from one of the module's own files"
            )));
        };
        let Some(imported) = imported else {
            return Err(linked.refuse(Some(use_), format!("{what} \"{spelled}\" is a namespace import, not a function")));
        };
        if linked.assigned.contains(spelled) {
            return Err(linked.refuse(Some(use_), format!("{what} \"{spelled}\" is assigned to elsewhere")));
        }
        if let Some(shadow) = linked.shadow_of(use_) {
            return Err(linked.refuse(Some(shadow), format!("{what} \"{spelled}\" is declared again in this file, shadowing the import")));
        }
        let Some(&target) = self.links[file].get(specifier) else {
            return Err(linked.refuse(Some(use_), format!("{what} \"{spelled}\" is imported from \"{specifier}\", which is not a file of the module's own")));
        };
        Exports::new(self, plugin).found(target, imported)?.ok_or_else(|| linked.refuse(Some(use_), format!(
            "{what} \"{spelled}\" is imported from \"{specifier}\", which exports no function of that name: neither its own nor one it re-exports from a file of the module's own"
        )))
    }
}

const EXPORT_STEPS: usize = 500_000;

type Found<'a> = Option<(&'a Value, usize)>;

#[derive(Clone, Copy)]
struct Star<'a> {
    from: usize,
    statement: &'a Value,
    to: usize,
}

#[derive(Default)]
struct Own<'a> {
    named: HashMap<String, &'a Value>,
    listed: HashMap<String, &'a Value>,
    namespaces: HashMap<String, &'a Value>,
    stars: Vec<Star<'a>>,
    foreign: Vec<&'a Value>,
}

fn declared_names(declaration: Option<&Value>) -> Vec<String> {
    let Some(declaration) = declaration else { return Vec::new() };
    if ty(declaration) != "VariableDeclaration" {
        return field(declaration, "id").map(|id| vec![name(id).to_string()]).unwrap_or_default();
    }
    let mut ids = Vec::new();
    for declarator in items(declaration, "declarations") {
        bound(&declarator["id"], &mut ids);
    }
    ids.into_iter().map(|id| name(id).to_string()).collect()
}

fn source_of(statement: &Value) -> &str {
    statement["source"]["value"].as_str().unwrap_or_default()
}

fn export_shown(exported: &str) -> &str {
    if exported == "default" { "the default export" } else { exported }
}

impl<'a> Own<'a> {
    fn of(file: usize, linked: &Linked<'a>, links: &HashMap<String, usize>) -> Self {
        let scanned: &'a Scanned = linked.scanned;
        let mut own = Own::default();
        for statement in items(&scanned.program, "body") {
            match ty(statement) {
                "ExportDefaultDeclaration" => {
                    own.named.insert("default".to_string(), statement);
                }
                "ExportNamedDeclaration" => {
                    for declared in declared_names(field(statement, "declaration")) {
                        own.named.insert(declared, statement);
                    }
                    for spec in items(statement, "specifiers") {
                        let exported = export_name(&spec["exported"]);
                        own.named.insert(exported.clone(), statement);
                        own.listed.insert(exported, spec);
                    }
                }
                "ExportAllDeclaration" => {
                    if let Some(exported) = field(statement, "exported") {
                        own.namespaces.insert(export_name(exported), statement);
                        continue;
                    }
                    match links.get(source_of(statement)) {
                        Some(&to) => own.stars.push(Star { from: file, statement, to }),
                        None => own.foreign.push(statement),
                    }
                }
                _ => {}
            }
        }
        own
    }
}

fn exported_as<'a>(linked: &Linked<'a>, spec: &'a Value, exported: &str) -> Checked<&'a Value> {
    let shown = export_shown(exported);
    let local = export_name(&spec["local"]);
    let Some(&function) = linked.functions.get(&local) else {
        return Err(linked.refuse(Some(spec), format!("{shown} is exported as \"{local}\", which is not a function declared at the top of this file")));
    };
    if linked.assigned.contains(&local) {
        return Err(linked.refuse(Some(spec), format!("{shown} (\"{local}\") is assigned to elsewhere")));
    }
    Ok(function)
}

fn exported_by<'a>(linked: &Linked<'a>, statement: &'a Value, exported: &str) -> Checked<Option<&'a Value>> {
    let shown = export_shown(exported);
    let unassigned = |spelled: &str, at: &Value| -> Checked<()> {
        if linked.assigned.contains(spelled) {
            return Err(linked.refuse(Some(at), format!("{shown} (\"{spelled}\") is assigned to elsewhere")));
        }
        Ok(())
    };
    if ty(statement) == "ExportDefaultDeclaration" && exported == "default" {
        let declaration = &statement["declaration"];
        match ty(declaration) {
            "FunctionDeclaration" => {
                if let Some(id) = field(declaration, "id") {
                    unassigned(name(id), declaration)?;
                }
                return Ok(Some(declaration));
            }
            "FunctionExpression" | "ArrowFunctionExpression" => return Ok(Some(declaration)),
            _ => {}
        }
        let function = if ty(declaration) == "Identifier" { linked.functions.get(name(declaration)).copied() } else { None };
        let Some(function) = function else {
            return Err(linked.refuse(Some(declaration), format!("{shown} is something other than a function declared at the top of this file")));
        };
        unassigned(name(declaration), declaration)?;
        return Ok(Some(function));
    }
    if ty(statement) != "ExportNamedDeclaration" {
        return Ok(None);
    }
    let declaration = field(statement, "declaration");
    if let Some(function) = declaration.filter(|declaration| ty(declaration) == "FunctionDeclaration" && is_identifier_named(field(declaration, "id"), exported)) {
        unassigned(exported, function)?;
        return Ok(Some(function));
    }
    if let Some(declaration) = declaration.filter(|declaration| ty(declaration) == "VariableDeclaration") {
        if let Some(declarator) = items(declaration, "declarations").iter().find(|declarator| is_identifier_named(Some(&declarator["id"]), exported)) {
            let init = field(declarator, "init").filter(|init| matches!(ty(init), "FunctionExpression" | "ArrowFunctionExpression"));
            return match init {
                Some(init) if declaration["kind"] == "const" => Ok(Some(init)),
                _ => Err(linked.refuse(Some(declarator), format!("{shown} is exported as something other than a const function"))),
            };
        }
    }
    if declared_names(declaration).iter().any(|declared| declared == exported) {
        return Err(linked.refuse(Some(statement), format!("{shown} is exported as something other than a function declared at the top of this file")));
    }
    match items(statement, "specifiers").iter().find(|spec| export_name(&spec["exported"]) == exported) {
        Some(spec) if field(statement, "source").is_none() => exported_as(linked, spec, exported).map(Some),
        _ => Ok(None),
    }
}

#[derive(Clone, Default)]
struct Table<'a> {
    givers: HashMap<String, Vec<usize>>,
    parents: HashMap<usize, Vec<Star<'a>>>,
    wild: Vec<usize>,
}

fn add_star<'a>(map: &mut HashMap<usize, Vec<Star<'a>>>, at: usize, star: Star<'a>) {
    let list = map.entry(at).or_default();
    if !list.iter().any(|seen| seen.from == star.from && same(seen.statement, star.statement)) {
        list.push(star);
    }
}

struct Exports<'m, 'a> {
    module: &'m Module<'a>,
    plugin: &'m str,
    own: Vec<Own<'a>>,
    tables: HashMap<usize, Table<'a>>,
    steps: usize,
    read: HashMap<(usize, String), Found<'a>>,
    open: HashMap<(usize, String), usize>,
    held: HashMap<(usize, String), Found<'a>>,
    depth: usize,
    lowest: usize,
}

impl<'m, 'a> Exports<'m, 'a> {
    fn new(module: &'m Module<'a>, plugin: &'m str) -> Self {
        let own = module.files.iter().zip(&module.links).enumerate().map(|(file, (linked, links))| Own::of(file, linked, links)).collect();
        Self { module, plugin, own, tables: HashMap::new(), steps: 0, read: HashMap::new(), open: HashMap::new(), held: HashMap::new(), depth: 0, lowest: 0 }
    }

    fn step(&mut self, file: usize, taken: usize) -> Checked<()> {
        self.steps += taken;
        if self.steps > EXPORT_STEPS {
            return Err(self.module.files[file].refuse(None, format!(
                "the re-exports of \"{}\" took {} steps to follow, more than the {EXPORT_STEPS} a scan allows: write fewer `export *`, or import each name from the file that declares it",
                self.plugin, self.steps
            )));
        }
        Ok(())
    }

    fn linked_from(&self, file: usize, specifier: &str, exported: &str) -> Checked<usize> {
        self.module.links[file].get(specifier).copied().ok_or_else(|| self.module.files[file].refuse(None, format!(
            "\"{exported}\" is looked for through a re-export from \"{specifier}\", which is not a file of the module's own: nothing is followed through it"
        )))
    }

    fn found(&mut self, file: usize, exported: &str) -> Checked<Found<'a>> {
        let key = (file, exported.to_string());
        if let Some(&found) = self.read.get(&key) {
            return Ok(found);
        }
        let held = self.held.get(&key).copied();
        let open = self.open.get(&key).copied();
        if held.is_some() || open.is_some() {
            self.lowest = self.lowest.min(open.unwrap_or(0));
            return Ok(held.flatten());
        }
        let (depth, lowest) = (self.depth, self.lowest);
        self.step(file, 1)?;
        self.depth = depth + 1;
        self.lowest = depth;
        self.open.insert(key.clone(), depth);
        let found = self.choose(file, exported);
        if let Ok(answer) = &found {
            if self.lowest == depth {
                self.read.insert(key.clone(), *answer);
            } else {
                self.held.insert(key.clone(), *answer);
            }
        }
        self.lowest = lowest.min(self.lowest);
        self.depth = depth;
        self.open.remove(&key);
        if depth == 0 {
            self.open.clear();
            self.held.clear();
        }
        found
    }

    fn choose(&mut self, file: usize, exported: &str) -> Checked<Found<'a>> {
        let namespace = self.own[file].namespaces.contains_key(exported);
        if self.own[file].named.contains_key(exported) || exported == "default" && namespace {
            return self.given(file, exported);
        }
        if exported == "default" {
            return Ok(None);
        }
        let table = self.table(file)?;
        let givers = table.givers.get(exported).cloned().unwrap_or_default();
        if namespace || !table.wild.is_empty() || givers.len() > 1 {
            return self.through_stars(file, exported);
        }
        match givers.first() {
            Some(&giver) => self.given(giver, exported),
            None => Ok(None),
        }
    }

    fn given(&mut self, file: usize, exported: &str) -> Checked<Found<'a>> {
        let module = self.module;
        let linked = &module.files[file];
        let own = &self.own[file];
        if let Some(&namespace) = own.namespaces.get(exported) {
            return Err(linked.refuse(Some(namespace), format!(
                "{} is the namespace of \"{}\" (export * as), not a function",
                export_shown(exported), source_of(namespace)
            )));
        }
        let named = own.named.get(exported).copied();
        let listed = own.listed.get(exported).copied();
        let named_export = named.filter(|statement| ty(statement) == "ExportNamedDeclaration");
        if let (Some(listed), Some(source)) = (listed, named_export.and_then(|statement| field(statement, "source"))) {
            let target = self.linked_from(file, source["value"].as_str().unwrap_or_default(), exported)?;
            return self.found(target, &export_name(&listed["local"]));
        }
        if let Some(listed) = listed {
            return Ok(Some((exported_as(linked, listed, exported)?, file)));
        }
        let declarators = named_export.and_then(|statement| field(statement, "declaration"))
            .filter(|declaration| ty(declaration) == "VariableDeclaration")
            .map_or(0, |declaration| items(declaration, "declarations").len());
        self.step(file, declarators)?;
        let Some(named) = named else { return Ok(None) };
        Ok(exported_by(linked, named, exported)?.map(|function| (function, file)))
    }

    fn table(&mut self, root: usize) -> Checked<&Table<'a>> {
        if !self.tables.contains_key(&root) {
            let mut table = Table::default();
            let mut seen = HashSet::from([root]);
            let mut stack = vec![root];
            while let Some(at) = stack.pop() {
                let own = &self.own[at];
                let names: Vec<String> = if at == root { Vec::new() } else { own.named.keys().chain(own.namespaces.keys()).cloned().collect() };
                let stars = own.stars.clone();
                let foreign = !own.foreign.is_empty();
                self.step(root, stars.len() + names.len() + 1)?;
                if foreign {
                    table.wild.push(at);
                }
                for spelled in names.into_iter().filter(|spelled| spelled != "default") {
                    let givers = table.givers.entry(spelled).or_default();
                    if !givers.contains(&at) {
                        givers.push(at);
                    }
                }
                for star in stars {
                    add_star(&mut table.parents, star.to, star);
                    if seen.insert(star.to) {
                        stack.push(star.to);
                    }
                }
            }
            self.tables.insert(root, table);
        }
        Ok(&self.tables[&root])
    }

    fn toward(&mut self, root: usize, exported: &str) -> Checked<HashMap<usize, Vec<Star<'a>>>> {
        let table = self.table(root)?.clone();
        let mut toward = HashMap::new();
        let mut seen = HashSet::new();
        let mut stack: Vec<usize> = table.givers.get(exported).cloned().unwrap_or_default();
        stack.extend(&table.wild);
        while let Some(at) = stack.pop() {
            let parents = if seen.contains(&at) { Vec::new() } else { table.parents.get(&at).cloned().unwrap_or_default() };
            seen.insert(at);
            self.step(root, parents.len() + 1)?;
            for star in parents {
                add_star(&mut toward, star.from, star);
                stack.push(star.from);
            }
        }
        Ok(toward)
    }

    fn through_stars(&mut self, root: usize, exported: &str) -> Checked<Found<'a>> {
        let toward = self.toward(root, exported)?;
        let mut visited = HashSet::new();
        self.star_walk(root, root, exported, &toward, &mut visited)
    }

    fn star_walk(&mut self, root: usize, at: usize, exported: &str, toward: &HashMap<usize, Vec<Star<'a>>>, visited: &mut HashSet<usize>) -> Checked<Found<'a>> {
        let again = !visited.insert(at);
        self.step(root, 1)?;
        if again {
            return Ok(None);
        }
        if self.own[at].named.contains_key(exported) {
            return self.given(at, exported);
        }
        let own = &self.own[at];
        let mut statements: Vec<(&'a Value, Option<usize>)> = own.namespaces.get(exported).into_iter().chain(&own.foreign)
            .map(|&statement| (statement, None)).collect();
        statements.extend(toward.get(&at).into_iter().flatten().map(|star| (star.statement, Some(star.to))));
        statements.sort_by_key(|&(statement, _)| start(statement));
        self.step(root, statements.len())?;
        let mut held: Found<'a> = None;
        for (statement, to) in statements {
            let found = if field(statement, "exported").is_some() {
                self.given(at, exported)?
            } else {
                let to = match to {
                    Some(to) => to,
                    None => self.linked_from(at, source_of(statement), exported)?,
                };
                self.star_walk(root, to, exported, toward, visited)?
            };
            if let (Some((function, _)), Some((kept, _))) = (found, held) {
                if !same(function, kept) {
                    return Err(self.module.files[at].refuse(Some(statement), format!(
                        "{exported} is given by more than one `export *` of this file, each from a different declaration: the engine binds neither"
                    )));
                }
            }
            held = found.or(held);
        }
        Ok(held)
    }
}

fn method_problem(joined: &str) -> Option<&'static str> {
    static JOINED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^[\p{ID_Start}$_][\p{ID_Continue}$\x{200C}\x{200D}]*\.[\p{ID_Start}$_][\p{ID_Continue}$\x{200C}\x{200D}]*$").expect("static regex")
    });
    static NAMEABLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^[[\p{ID_Start}$_]--\p{Default_Ignorable_Code_Point}][[\p{ID_Continue}$]--\p{Default_Ignorable_Code_Point}]*\.[[\p{ID_Start}$_]--\p{Default_Ignorable_Code_Point}][[\p{ID_Continue}$]--\p{Default_Ignorable_Code_Point}]*$").expect("static regex")
    });
    let engine_event = crate::mods::HOOK_EVENTS.contains(&joined)
        || joined.strip_prefix("classic.").is_some_and(|event| crate::plugin_hooks::EVENTS.contains(&event));
    if engine_event {
        return Some("which is an event of the engine's; name the method otherwise");
    }
    (JOINED.is_match(joined) && !NAMEABLE.is_match(joined)).then_some("which no hook can name")
}

fn core_noun(noun: &str) -> bool {
    ["plugin", "ui", "theme", "model", "audio", "mcp", "session", "turn", "prompt", "tool", "command", "config", "telemetry", "agent",
        "fs", "store", "state", "clock", "http", "process", "settings", "env", "vcs", "wasm"].contains(&noun)
}

fn cut(spelled: &str) -> String {
    let total = spelled.encode_utf16().count();
    if total <= 100 {
        return spelled.to_string();
    }
    let kept: String = spelled.chars().scan(0, |units, ch| {
        *units += ch.len_utf16();
        (*units <= 100).then_some(ch)
    }).collect();
    let shown = format!("{kept}\u{2026} [+{} chars]", total - kept.encode_utf16().count());
    if spelled.starts_with('"') { format!("{shown}\"") } else { shown }
}

struct Hook<'l, 'a> {
    linked: &'l Linked<'a>,
}

struct Nouns {
    added: Vec<String>,
    added_unless_there: Vec<String>,
    refused: Vec<String>,
    streams: Vec<String>,
}

impl<'a> Hook<'_, 'a> {
    fn refuse(&self, node: Option<&Value>, part: impl Into<String>) -> Refused {
        self.linked.refuse(node, part)
    }

    fn parent_of(&self, node: &Value) -> Option<&'a Value> {
        self.linked.parent_of(node)
    }

    fn function(&self, hook: &'a Value) -> Checked<Form> {
        if flag(hook, "generator") {
            return Err(self.refuse(Some(hook), "a generator"));
        }
        let params = items(hook, "params");
        if params.len() > 3 {
            return Err(self.refuse(Some(hook), "a hook with more than ($, e, next)"));
        }
        if let Some(param) = params.iter().find(|param| ty(param) != "Identifier") {
            return Err(self.refuse(Some(param), "a parameter that is not a plain name"));
        }
        let mut forbidden = references(hook, "arguments", true);
        forbidden.extend(references(hook, "eval", false));
        if let Some(&used) = forbidden.first() {
            return Err(self.refuse(Some(used), format!("a use of {}", name(used))));
        }
        let event = params.get(1);
        let next = params.get(2);
        if let Some(event) = event {
            self.event_unwritten(hook, event)?;
        }
        let returned = self.returned(hook)?;
        match (event, next) {
            (Some(event), Some(next)) => self.with_next(hook, event, next, returned),
            _ => self.without_next(returned, hook),
        }
    }

    fn returned(&self, hook: &'a Value) -> Checked<&'a Value> {
        let body = &hook["body"];
        if ty(body) != "BlockStatement" {
            return Ok(body);
        }
        let mut returns = Vec::new();
        walk(body, &|node| is_function(node), &mut |node, _, _| {
            if ty(node) == "ReturnStatement" {
                returns.push(node);
            }
        });
        let last = items(body, "body").last();
        if let Some(early) = returns.iter().copied().find(|statement| !same_opt(Some(*statement), last)) {
            return Err(self.refuse(Some(early), "a return that is not the one last statement of the hook's body"));
        }
        let Some(last) = last.filter(|last| ty(last) == "ReturnStatement") else {
            return Err(self.refuse(Some(last.unwrap_or(body)), "a hook whose last statement is not its return"));
        };
        field(last, "argument").ok_or_else(|| self.refuse(Some(last), "a return with no value"))
    }

    fn without_next(&self, returned: &'a Value, hook: &'a Value) -> Checked<Form> {
        if ty(returned) != "ObjectExpression" {
            return Err(self.refuse(Some(returned), "a hook with no next that returns anything but an object literal"));
        }
        let nouns = self.nouns(returned, &|_| false, &params_of(hook))?;
        Ok(Form { added: nouns.added, added_unless_there: nouns.added_unless_there, refused: nouns.refused, withheld: Withheld::Everything, streams: nouns.streams })
    }

    fn with_next(&self, hook: &'a Value, event: &'a Value, next: &'a Value, returned: &'a Value) -> Checked<Form> {
        let (event_name, next_name) = (name(event), name(next));
        let calls_next = |node: Option<&Value>| node.is_some_and(|node| {
            let arguments = items(node, "arguments");
            ty(node) == "CallExpression" && !flag(node, "optional") && is_identifier_named(field(node, "callee"), next_name)
                && arguments.len() == 1 && is_identifier_named(arguments.first(), event_name)
        });
        let awaits_next = |node: &Value| ty(node) == "AwaitExpression" && calls_next(field(node, "argument"));
        self.declared_once(hook, next)?;
        let used: Vec<&Value> = references(hook, next_name, false).into_iter().filter(|use_| !self.reads_next(use_)).collect();
        let Some(call) = used.first().copied() else {
            return Err(self.refuse(Some(next), "a next parameter the hook never calls"));
        };
        if let Some(&again) = used.get(1) {
            return Err(self.refuse(Some(again), format!("{next_name} called or used more than once")));
        }
        let called = self.parent_of(call);
        if !calls_next(called) {
            return Err(self.refuse(Some(call), format!("{next_name} used as anything but {next_name}({event_name})")));
        }
        let called = called.expect("calls_next holds a node");
        let binding = self.bound_next(hook, &awaits_next)?;
        if binding.is_none() && !self.in_return(called, returned) {
            return Err(self.refuse(Some(call), format!(
                "{next_name}({event_name}) anywhere but as await {next_name}({event_name}) in the hook's one const or its return"
            )));
        }
        if let Some((beneath, _)) = &binding {
            self.beneath_used_in_form(hook, beneath, returned)?;
        }
        let withheld = binding.as_ref().map(|(_, withheld)| withheld.clone()).unwrap_or_default();
        let is_beneath = |node: &Value| match &binding {
            Some((beneath, _)) => ty(node) == "Identifier" && name(node) == beneath,
            None => awaits_next(node),
        };
        if is_beneath(returned) || binding.is_none() && calls_next(Some(returned)) {
            return Ok(Form { added: Vec::new(), added_unless_there: Vec::new(), refused: Vec::new(), withheld: Withheld::Nouns(withheld), streams: Vec::new() });
        }
        if ty(returned) != "ObjectExpression" {
            return Err(self.refuse(Some(returned), "a return of anything but the forms above"));
        }
        let mut names = params_of(hook);
        if let Some((beneath, _)) = &binding {
            names.insert(beneath.clone());
        }
        let nouns = self.nouns(returned, &is_beneath, &names)?;
        if !items(returned, "properties").iter().any(|property| ty(property) == "SpreadElement") {
            return Err(self.refuse(Some(returned), "a return with no spread of the value of next(e); to withhold everything, leave next out of the parameters"));
        }
        if let Some(both) = nouns.added.iter().chain(&nouns.added_unless_there).find(|noun| withheld.contains(noun)) {
            return Err(self.refuse(Some(returned), format!("{} both withheld and written", crate::plugin_validate::noun_shown(both))));
        }
        Ok(Form { added: nouns.added, added_unless_there: nouns.added_unless_there, refused: nouns.refused, withheld: Withheld::Nouns(withheld), streams: nouns.streams })
    }

    fn reads_next(&self, use_: &Value) -> bool {
        self.parent_of(use_).is_some_and(|parent| {
            ty(parent) == "MemberExpression" && same_opt(field(parent, "object"), Some(use_)) && !flag(parent, "computed")
                && field(parent, "property").is_some_and(|property| ty(property) == "Identifier" && NEXT_READS.contains(&name(property)))
        })
    }

    fn in_return(&self, call: &Value, returned: &Value) -> bool {
        let parent = self.parent_of(call);
        if same(call, returned) || !parent.is_some_and(|parent| ty(parent) == "AwaitExpression") {
            return same(call, returned);
        }
        let awaited = parent.expect("checked above");
        let spread = self.parent_of(awaited);
        same(awaited, returned) || spread.is_some_and(|spread| ty(spread) == "SpreadElement" && same_opt(self.parent_of(spread), Some(returned)))
    }

    fn bound_next(&self, hook: &'a Value, awaits_next: &dyn Fn(&Value) -> bool) -> Checked<Option<(String, Vec<String>)>> {
        let body = &hook["body"];
        if ty(body) != "BlockStatement" {
            return Ok(None);
        }
        for statement in items(body, "body") {
            if ty(statement) != "VariableDeclaration" || statement["kind"] != "const" || items(statement, "declarations").len() != 1 {
                continue;
            }
            let declarator = &items(statement, "declarations")[0];
            if field(declarator, "init").is_some_and(awaits_next) {
                return self.binding(hook, &declarator["id"]).map(Some);
            }
        }
        Ok(None)
    }

    fn binding(&self, hook: &'a Value, id: &'a Value) -> Checked<(String, Vec<String>)> {
        if ty(id) == "Identifier" {
            self.declared_once(hook, id)?;
            return Ok((name(id).to_string(), Vec::new()));
        }
        if ty(id) != "ObjectPattern" {
            return Err(self.refuse(Some(id), "a binding of next(e) that is not a name or a destructure"));
        }
        let properties = items(id, "properties");
        let rest = properties.last().filter(|rest| ty(rest) == "RestElement" && ty(&rest["argument"]) == "Identifier");
        let Some(rest) = rest else {
            return Err(self.refuse(Some(id), "a destructure of next(e) with no plain rest"));
        };
        self.declared_once(hook, &rest["argument"])?;
        let mut withheld = Vec::new();
        for property in &properties[..properties.len() - 1] {
            let key = &property["key"];
            let value = &property["value"];
            if ty(property) != "Property" || flag(property, "computed") || !flag(property, "shorthand") || ty(key) != "Identifier"
                || ty(value) != "Identifier" || name(key) == "__proto__" {
                return Err(self.refuse(Some(property), "a key in the destructure of next(e) that is not a plain name"));
            }
            self.declared_once(hook, value)?;
            if let Some(&read) = references(hook, name(value), false).first() {
                return Err(self.refuse(Some(read), format!("a read of {}, which the hook withholds", name(read))));
            }
            withheld.push(name(key).to_string());
        }
        Ok((name(&rest["argument"]).to_string(), withheld))
    }

    fn beneath_used_in_form(&self, hook: &'a Value, beneath: &str, returned: &'a Value) -> Checked<()> {
        let shown = cut(beneath);
        for use_ in references(hook, beneath, false) {
            let parent = self.parent_of(use_);
            let in_return = same(use_, returned)
                || parent.is_some_and(|parent| ty(parent) == "SpreadElement" && same_opt(self.parent_of(parent), Some(returned)));
            if !in_return && !self.called_noun(use_) {
                return Err(self.refuse(Some(use_), format!(
                    "a use of {shown} other than the return, {shown}.noun.event(...), {shown}.plugin.root and {shown}.plugin.name"
                )));
            }
        }
        Ok(())
    }

    fn called_noun(&self, use_: &Value) -> bool {
        let noun = self.parent_of(use_);
        let method = noun.and_then(|noun| self.parent_of(noun));
        let reads = |member: Option<&Value>, object: Option<&Value>| member.is_some_and(|member| {
            ty(member) == "MemberExpression" && same_opt(field(member, "object"), object) && !flag(member, "computed") && !flag(member, "optional")
        });
        if !reads(noun, Some(use_)) || !reads(method, noun) {
            return false;
        }
        let (noun, method) = (noun.expect("checked"), method.expect("checked"));
        if ty(&noun["property"]) != "Identifier" || ty(&method["property"]) != "Identifier" {
            return false;
        }
        let user = self.parent_of(method);
        let (noun_name, method_name) = (name(&noun["property"]), name(&method["property"]));
        if noun_name != PLUGIN_NOUN {
            return noun_name != "__proto__" && method_name != "__proto__"
                && user.is_some_and(|user| ty(user) == "CallExpression" && same_opt(field(user, "callee"), Some(method)) && !flag(user, "optional"));
        }
        PLUGIN_READS.contains(&method_name) && !self.writes(use_) && !passed_on(method, user)
    }

    fn nouns(&self, returned: &'a Value, is_beneath: &dyn Fn(&Value) -> bool, names: &HashSet<String>) -> Checked<Nouns> {
        let properties = items(returned, "properties");
        let spread_at = properties.iter().position(|property| ty(property) == "SpreadElement");
        let mut out = Nouns { added: Vec::new(), added_unless_there: Vec::new(), refused: Vec::new(), streams: Vec::new() };
        let mut keys = HashSet::new();
        for (index, property) in properties.iter().enumerate() {
            if ty(property) == "SpreadElement" {
                if !is_beneath(&property["argument"]) {
                    return Err(self.refuse(Some(property), "a spread of anything but the value of next(e)"));
                }
                if Some(index) != spread_at {
                    return Err(self.refuse(Some(property), "a spread of the value of next(e) more than once"));
                }
                continue;
            }
            let noun = self.key(property)?;
            let shown = crate::plugin_validate::noun_shown(&noun);
            if !keys.insert(noun.clone()) {
                return Err(self.refuse(Some(property), format!("the key {shown} written twice")));
            }
            let value = &property["value"];
            if !names_a_value(value, names) {
                return Err(self.refuse(Some(value), format!("the value of {shown}, which is not an object, a name or a call")));
            }
            let list = if spread_at.is_some_and(|spread| index < spread) { &mut out.added_unless_there } else { &mut out.added };
            list.push(noun.clone());
            let object = ty(value) == "ObjectExpression";
            if object && !core_noun(&noun) {
                for method in items(value, "properties") {
                    let Some(method_name) = property_name(method) else { continue };
                    if let Some(problem) = method_problem(&format!("{noun}.{method_name}")) {
                        out.refused.push(format!("$.{shown}.{}, {problem}", crate::plugin_validate::noun_shown(&method_name)));
                    }
                }
            }
            let methods: Vec<&Value> = if object { items(value, "properties").iter().collect() } else { vec![value] };
            let written = |method: &Value| ty(method) == "Property" && !flag(method, "computed") && method["kind"] == "init"
                && ty(&method["value"]).ends_with("FunctionExpression");
            for method in methods.iter().filter(|method| written(method)) {
                if flag(&method["value"], "async") && flag(&method["value"], "generator") {
                    let key = &method["key"];
                    let spelled = if ty(key) == "Identifier" { name(key).to_string() } else { export_name(key) };
                    out.streams.push(format!("{noun}.{spelled}"));
                }
            }
            if !methods.iter().all(|method| written(method)) {
                out.streams.push(format!("{noun}.*"));
            }
        }
        Ok(out)
    }

    fn key(&self, property: &Value) -> Checked<String> {
        if flag(property, "computed") {
            return Err(self.refuse(Some(property), "a computed key"));
        }
        if property["kind"] != "init" {
            return Err(self.refuse(Some(property), "an accessor"));
        }
        if flag(property, "method") {
            return Err(self.refuse(Some(property), "a method"));
        }
        let key = &property["key"];
        let spelled = match ty(key) {
            "Identifier" => Some(name(key).to_string()),
            "Literal" => key["value"].as_str().map(str::to_string),
            _ => None,
        };
        let Some(spelled) = spelled else { return Err(self.refuse(Some(property), "a key that is not a plain name")) };
        match spelled.as_str() {
            "__proto__" => Err(self.refuse(Some(property), "a __proto__ key")),
            "then" => Err(self.refuse(Some(property), "a then key")),
            _ => Ok(spelled),
        }
    }

    fn declared_once(&self, hook: &'a Value, id: &'a Value) -> Checked<()> {
        let spelled = name(id);
        match declarations(hook, spelled).into_iter().find(|declared| !same(declared, id)) {
            Some(again) => Err(self.refuse(Some(again), format!("\"{spelled}\" declared a second time in the hook"))),
            None => Ok(()),
        }
    }

    fn event_unwritten(&self, hook: &'a Value, event: &'a Value) -> Checked<()> {
        let spelled = name(event);
        let again = declarations(hook, spelled).into_iter().find(|declared| !same(declared, event) && !self.in_inner_function(declared, hook));
        if let Some(again) = again {
            return Err(self.refuse(Some(again), format!("\"{spelled}\" declared a second time in the hook")));
        }
        if let Some(written) = references(hook, spelled, false).into_iter().find(|use_| self.writes(use_)) {
            return Err(self.refuse(Some(written), format!("a write to {spelled}")));
        }
        Ok(())
    }

    fn in_inner_function(&self, declared: &Value, hook: &Value) -> bool {
        let parent = self.parent_of(declared);
        let names_function = parent.is_some_and(|parent| ty(parent) == "FunctionDeclaration" && same_opt(field(parent, "id"), Some(declared)));
        let mut at = if names_function { parent.and_then(|parent| self.parent_of(parent)) } else { parent };
        while let Some(node) = at.filter(|node| !same(node, hook)) {
            if is_function(node) {
                return true;
            }
            at = self.parent_of(node);
        }
        false
    }

    fn writes(&self, use_: &Value) -> bool {
        let mut target: &Value = use_;
        while let Some(parent) = self.parent_of(target).filter(|parent| {
            ty(parent) == "ChainExpression" || ty(parent) == "MemberExpression" && same_opt(field(parent, "object"), Some(target))
        }) {
            target = parent;
        }
        let Some(parent) = self.parent_of(target) else { return false };
        let is = |key: &str| field(parent, key).is_some_and(|child| same(child, target));
        match ty(parent) {
            "AssignmentExpression" | "AssignmentPattern" | "ForInStatement" | "ForOfStatement" => is("left"),
            "UpdateExpression" | "ArrayPattern" | "RestElement" => true,
            "UnaryExpression" => parent["operator"] == "delete",
            "Property" => is("value") && self.parent_of(parent).is_some_and(|object| ty(object) == "ObjectPattern"),
            "CallExpression" => is("callee") && ty(target) == "MemberExpression" && !flag(target, "computed")
                && ty(&target["property"]) == "Identifier" && WRITING_METHODS.contains(&name(&target["property"])),
            _ => false,
        }
    }
}

fn passed_on(read: &Value, user: Option<&Value>) -> bool {
    let Some(user) = user else { return false };
    let is = |key: &str| field(user, key).is_some_and(|child| same(child, read));
    match ty(user) {
        "MemberExpression" => is("object"),
        "TaggedTemplateExpression" => is("tag"),
        "CallExpression" | "NewExpression" => is("callee"),
        "VariableDeclarator" => ty(&user["id"]) != "Identifier",
        "AssignmentExpression" => is("right") && ty(&user["left"]) != "Identifier",
        _ => false,
    }
}

fn property_name(property: &Value) -> Option<String> {
    if ty(property) != "Property" || flag(property, "computed") {
        return None;
    }
    let key = &property["key"];
    match ty(key) {
        "Identifier" => Some(name(key).to_string()),
        "Literal" => Some(key["value"].as_str().map_or_else(|| key["value"].to_string(), str::to_string)),
        _ => None,
    }
}

fn names_a_value(value: &Value, names: &HashSet<String>) -> bool {
    match ty(value) {
        "ObjectExpression" | "CallExpression" | "NewExpression" => true,
        "MemberExpression" => {
            let mut root = value;
            while ty(root) == "MemberExpression" {
                root = &root["object"];
            }
            ty(root) != "Identifier" || !names.contains(name(root))
        }
        "Identifier" => !VALUE_NAMES.contains(&name(value)) && !names.contains(name(value)),
        "AwaitExpression" => names_a_value(&value["argument"], names),
        _ => false,
    }
}

fn params_of(hook: &Value) -> HashSet<String> {
    items(hook, "params").iter().filter(|param| ty(param) == "Identifier").map(|param| name(param).to_string()).collect()
}

fn on_names(program: &Value) -> HashSet<String> {
    let mut names = HashSet::new();
    for statement in items(program, "body").iter().filter(|statement| ty(statement) == "ExportNamedDeclaration") {
        let Some(declaration) = field(statement, "declaration") else { continue };
        let function = match ty(declaration) {
            "FunctionDeclaration" if is_identifier_named(field(declaration, "id"), "register") => Some(declaration),
            "VariableDeclaration" => items(declaration, "declarations").iter()
                .find(|declarator| is_identifier_named(Some(&declarator["id"]), "register"))
                .and_then(|declarator| field(declarator, "init")).filter(|init| matches!(ty(init), "FunctionExpression" | "ArrowFunctionExpression")),
            _ => None,
        };
        if let Some(first) = function.and_then(|function| items(function, "params").first()).filter(|first| ty(first) == "Identifier") {
            names.insert(name(first).to_string());
        }
    }
    if names.is_empty() {
        names.insert("on".to_string());
    }
    names
}

fn literal_text(node: &Value) -> Option<String> {
    match ty(node) {
        "Literal" => node["value"].as_str().map(str::to_string),
        "TemplateLiteral" if items(node, "expressions").is_empty() && items(node, "quasis").len() == 1 => {
            items(node, "quasis")[0]["value"]["cooked"].as_str().map(str::to_string)
        }
        _ => None,
    }
}

fn scanned(path: &Path, source: &str) -> Option<Scanned> {
    let compiled = crate::mods::transform::loader_for(path) != crate::mods::transform::Loader::Js;
    let text = crate::mods::transform::compile(path, source).ok()?;
    let allocator = Allocator::default();
    let options = ParseOptions { preserve_parens: false, ..Default::default() };
    let parsed = Parser::new(&allocator, &text, SourceType::mjs()).with_options(options).parse();
    if !parsed.diagnostics.is_empty() {
        return None;
    }
    let program = serde_json::from_str(&parsed.program.to_estree_json(false, false)).ok()?;
    Some(Scanned { path: path.to_path_buf(), text, compiled, program })
}

pub(crate) fn engine_form(plugin: &str, files: &[PathBuf]) -> Option<EngineForm> {
    let (plugin, files) = (plugin.to_string(), files.to_vec());
    std::thread::Builder::new()
        .name("engine-form".into())
        .stack_size(STACK)
        .spawn(move || read(&plugin, &files))
        .ok()?
        .join()
        .ok()
        .flatten()
}

fn read(plugin: &str, paths: &[PathBuf]) -> Option<EngineForm> {
    let scanned: Vec<Scanned> = paths.iter()
        .filter_map(|path| std::fs::read_to_string(path).ok().and_then(|source| scanned(path, &source)))
        .collect();
    let files: Vec<Linked<'_>> = scanned.iter().map(Linked::new).collect();
    let links = files.iter().map(|linked| {
        let importer = &linked.scanned.path;
        let mut links = HashMap::new();
        let specifiers = items(&linked.scanned.program, "body").iter()
            .filter(|statement| matches!(ty(statement), "ImportDeclaration" | "ExportAllDeclaration" | "ExportNamedDeclaration"))
            .filter_map(|statement| field(statement, "source").and_then(|source| source["value"].as_str()));
        for specifier in specifiers {
            let base = crate::hooks_module_scan::lexical(&importer.parent().unwrap_or(Path::new("")).join(specifier));
            let target = crate::hooks_module_scan::candidates(base).into_iter()
                .find_map(|candidate| files.iter().position(|file| file.scanned.path == candidate));
            if let Some(target) = target {
                links.insert(specifier.to_string(), target);
            }
        }
        links
    }).collect();
    let module = Module { files, links };
    // The module's registrations on `engine.create`, in source order.
    let mut registrations: Vec<(usize, &Value)> = Vec::new();
    for (index, linked) in module.files.iter().enumerate() {
        let on = on_names(&linked.scanned.program);
        walk(&linked.scanned.program, &|_| false, &mut |node, _, _| {
            if ty(node) == "CallExpression" && field(node, "callee").is_some_and(|callee| ty(callee) == "Identifier" && on.contains(name(callee)))
                && items(node, "arguments").first().and_then(literal_text).as_deref() == Some(ENGINE_CREATE) {
                registrations.push((index, node));
            }
        });
    }
    let (first_file, first) = *registrations.first()?;
    let outcome = (|| -> Checked<Form> {
        if let Some(&(file, second)) = registrations.get(1) {
            return Err(module.files[file].refuse(Some(second), "a second engine.create hook"));
        }
        let linked = &module.files[first_file];
        let arguments = items(first, "arguments");
        if arguments.len() >= 3 {
            return Err(linked.refuse(Some(&arguments[1]), "a matcher on the hook"));
        }
        let hook = arguments.last().expect("the pattern is an argument");
        if ty(hook) == "Identifier" {
            let (function, file) = module.named(plugin, first_file, hook, "the hook")?;
            return Hook { linked: &module.files[file] }.function(function);
        }
        if !matches!(ty(hook), "FunctionExpression" | "ArrowFunctionExpression") {
            return Err(linked.refuse(Some(first), "a hook that is not a function, inline or by name"));
        }
        Hook { linked }.function(hook)
    })();
    Some(match outcome {
        Ok(form) => EngineForm::InForm(form),
        Err(outside) => EngineForm::Outside(*outside),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(files: &[(&str, &str)]) -> (PathBuf, Vec<PathBuf>) {
        let root = std::env::temp_dir().join(format!("engine-form-{}", uuid::Uuid::new_v4().simple()));
        let mut paths = Vec::new();
        for (relative, source) in files {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, source).unwrap();
            paths.push(path);
        }
        (root, paths)
    }

    fn form_of(source: &str) -> Option<EngineForm> {
        let (root, paths) = module(&[("hooks/register.js", source)]);
        let form = engine_form("plugin", &paths);
        std::fs::remove_dir_all(root).ok();
        form
    }

    fn outside(source: &str) -> (Option<usize>, String) {
        match form_of(source) {
            Some(EngineForm::Outside(outside)) => (outside.line, outside.part),
            other => panic!("in form: {other:?}"),
        }
    }

    #[test]
    fn an_engine_create_hook_in_its_form_reads_what_it_adds_withholds_and_streams() {
        let form = form_of("export function register(on) {\n\
              on('engine.create', async ($, e, next) => {\n\
                const { process, ...beneath } = await next(e)\n\
                const extra = beneath.voice.say(1)\n\
                return { first: lead(), ...beneath, tail: { async *lines(e, { signal }) { yield 'one' }, count() { return 1 }, 'ui.render'() {} }, other: helper }\n\
              })\n\
            }\n");
        assert_eq!(form, Some(EngineForm::InForm(Form {
            added: vec!["tail".into(), "other".into()],
            added_unless_there: vec!["first".into()],
            refused: vec![],
            withheld: Withheld::Nouns(vec!["process".into()]),
            streams: vec!["first.*".into(), "tail.lines".into(), "other.*".into()],
        })));
        let refused = form_of("export function register(on) { on('engine.create', async ($, e, next) => ({ ...(await next(e)), skill: { prompt() {}, 'tool.call'() {} } })) }\n");
        let Some(EngineForm::InForm(refused)) = refused else { panic!("{refused:?}") };
        assert_eq!(refused.refused, ["$.skill.prompt, which is an event of the engine's; name the method otherwise"]);
        let alone = form_of("export function register(on) { on('engine.create', async ($) => ({ voice: { say() {} } })) }\n");
        let Some(EngineForm::InForm(alone)) = alone else { panic!("{alone:?}") };
        assert_eq!(alone.withheld, Withheld::Everything);
        assert_eq!(alone.added, ["voice"]);
        assert_eq!(form_of("export function register(on) { on('tool.call', ($, e, next) => next(e)) }\n"), None);
    }

    #[test]
    fn a_hook_outside_its_form_is_named_with_its_line() {
        assert_eq!(outside("export function register(on) {\n  on('engine.create', async ($, e, next) => {\n    if (e) return {}\n    return next(e)\n  })\n}\n"),
            (Some(3), "a return that is not the one last statement of the hook's body".to_string()));
        assert_eq!(outside("export function register(on) {\n  on('engine.create', ($, e, next) => next(e))\n  on('engine.create', ($, e, next) => next(e))\n}\n"),
            (Some(3), "a second engine.create hook".to_string()));
        assert_eq!(outside("export function register(on) {\n  on('engine.create', {}, ($, e, next) => next(e))\n}\n"),
            (Some(2), "a matcher on the hook".to_string()));
        assert_eq!(outside("export function register(on) { on('engine.create', async ($, e, next) => { const a = await next(e); const b = await next(e); return a }) }\n").1,
            "next called or used more than once");
        assert_eq!(outside("export function register(on) { on('engine.create', async ($, e, next) => ({ ...(await next(e)), then: {} })) }\n").1, "a then key");
        assert_eq!(outside("export function register(on) { on('engine.create', async ($, e, next) => { const b = await next(e); log(b); return b }) }\n").1,
            "a use of b other than the return, b.noun.event(...), b.plugin.root and b.plugin.name");
        assert_eq!(outside("export function register(on) { on('engine.create', async ($, e, next) => ({ voice: {}, ...(await next(e)), voice: {} })) }\n").1,
            "the key voice written twice");
        assert_eq!(outside("export function register(on) { on('engine.create', async ($, e, next) => ({ voice: {} })) }\n").1,
            "a next parameter the hook never calls");
        assert_eq!(outside("export function register(on) { on('engine.create', hook) }\n").1,
            "the hook \"hook\" is not a function declared at the top of this file (a function declaration, or a const bound to a function), nor imported from one of the module's own files");
    }

    #[test]
    fn a_hook_by_name_is_read_where_it_is_declared() {
        let (root, paths) = module(&[
            ("hooks/register.ts", "import { build } from './build'\nexport function register(on: any) { on('engine.create', build) }\n"),
            ("hooks/build.ts", "export const build = async ($: any, e: any, next: any) => {\n  const beneath = await next(e)\n  return { ...beneath, voice: { say() {} } }\n}\n"),
        ]);
        let Some(EngineForm::InForm(form)) = engine_form("plugin", &paths) else { panic!("not in form") };
        assert_eq!(form.added, ["voice"]);
        std::fs::write(&paths[1], "export const build = async ($: any, e: any, next: any) => {\n  const beneath = await next(e)\n  if (e) { return beneath }\n  return beneath\n}\n").unwrap();
        let Some(EngineForm::Outside(outside)) = engine_form("plugin", &paths) else { panic!("in form") };
        assert_eq!(outside.file, paths[1]);
        assert_eq!(outside.part, "a return that is not the one last statement of the hook's body");
        assert!(outside.line.is_some() && outside.excerpt.as_deref().is_some_and(|line| line.contains("return beneath")), "{outside:?}");
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_name_two_export_stars_give_from_different_declarations_is_refused() {
        let (root, paths) = module(&[
            ("hooks/register.js", "import { build } from './index.js'\nexport function register(on) { on('engine.create', build) }\n"),
            ("hooks/index.js", "export * from './a.js'\nexport * from './b.js'\n"),
            ("hooks/a.js", "export const build = async ($) => ({ voice: {} })\n"),
            ("hooks/b.js", "export const build = async ($) => ({ tone: {} })\n"),
            ("hooks/c.js", "export const build = async ($) => ({ chime: {} })\n"),
        ]);
        let Some(EngineForm::Outside(outside)) = engine_form("plugin", &paths) else { panic!("in form") };
        assert_eq!((outside.file.as_path(), outside.line), (paths[1].as_path(), Some(2)));
        assert_eq!(outside.part, "build is given by more than one `export *` of this file, each from a different declaration: the engine binds neither");
        std::fs::write(&paths[2], "export * from './c.js'\n").unwrap();
        std::fs::write(&paths[3], "export * from './c.js'\n").unwrap();
        let Some(EngineForm::InForm(form)) = engine_form("plugin", &paths) else { panic!("not in form") };
        assert_eq!(form.added, ["chime"]);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn the_nearest_declaration_of_a_hook_name_is_the_one_named() {
        let (line, part) = outside("export function register(on, hook) {\n  var hook = 1\n  on('engine.create', hook)\n}\nfunction hook($) { return { voice: {} } }\n");
        assert_eq!(line, Some(2));
        assert_eq!(part, "the hook \"hook\" is declared more than once in this file: this declaration hides the top-level function where it is used");
    }
}
