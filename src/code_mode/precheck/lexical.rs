use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::estree::{self as t, Node, Scopes};

pub(super) struct Lexical<'a> {
    pub names: Vec<String>,
    pub is_const: bool,
    pub assignment: Option<Node<'a>>,
    pub ready_at: f64,
}

pub(super) struct Inputs<'a> {
    pub tree: Node<'a>,
    pub wrapper: Node<'a>,
    pub lexicals: Vec<Lexical<'a>>,
    pub copies: HashSet<(usize, usize)>,
    pub block_functions: HashSet<(usize, usize)>,
    pub result: Option<(usize, usize)>,
}

const WILDCARD: &str = "*";

fn span(node: &Value) -> (usize, usize) {
    (t::start(node), t::end(node))
}

fn timer(name: &str) -> bool {
    matches!(name, "setTimeout" | "setInterval")
}

fn global_alias_root(name: &str) -> bool {
    matches!(name, "globalThis" | "self")
}

pub(super) fn find_wrapper(tree: Node<'_>) -> Option<Node<'_>> {
    let body = t::items(tree, "body");
    let last = body.last()?;
    let simple_vars = body[..body.len() - 1].iter().all(|statement| {
        t::ty(statement) == "VariableDeclaration"
            && statement["kind"] == "var"
            && t::items(statement, "declarations").iter().all(|d| {
                t::field(d, "id").is_some_and(|id| t::ty(id) == "Identifier") && t::field(d, "init").is_none()
            })
    });
    if !simple_vars || t::ty(last) != "ExpressionStatement" {
        return None;
    }
    let call = t::field(last, "expression")?;
    if t::ty(call) != "CallExpression" || !t::items(call, "arguments").is_empty() {
        return None;
    }
    let callee = t::field(call, "callee")?;
    let function = matches!(t::ty(callee), "ArrowFunctionExpression" | "FunctionExpression");
    (function && t::items(callee, "params").is_empty() && !t::flag(callee, "generator")).then_some(callee)
}

struct Use {
    name: String,
    at: f64,
    holder: Option<String>,
    timer_at: Option<usize>,
    is_target: bool,
    may_be_early: bool,
}

struct Binding<'a> {
    node: Node<'a>,
    defaults: Vec<Node<'a>>,
}

fn binding_targets<'a>(node: Option<Node<'a>>, defaults: &[Node<'a>], out: &mut HashMap<String, Binding<'a>>) {
    let Some(node) = node else { return };
    match t::ty(node) {
        "Identifier" => {
            out.insert(t::name(node).to_owned(), Binding { node, defaults: defaults.to_vec() });
        }
        "AssignmentPattern" => {
            let mut more = defaults.to_vec();
            more.extend(t::field(node, "right"));
            binding_targets(t::field(node, "left"), &more, out);
        }
        "RestElement" => binding_targets(t::field(node, "argument"), defaults, out),
        "ArrayPattern" => {
            for element in t::items(node, "elements") {
                binding_targets(Some(element).filter(|e| !e.is_null()), defaults, out);
            }
        }
        "ObjectPattern" => {
            for property in t::items(node, "properties") {
                let target = if t::ty(property) == "Property" { t::field(property, "value") } else { Some(property) };
                binding_targets(target, defaults, out);
            }
        }
        _ => {}
    }
}

fn after_own_binding(at: usize, binding: Option<&Binding<'_>>) -> bool {
    binding.is_some_and(|b| at >= t::end(b.node) && !b.defaults.iter().any(|d| at >= t::start(d) && at < t::end(d)))
}

fn is_value_reference(node: &Value) -> bool {
    t::ty(node) == "Identifier"
        || t::ty(node) == "MemberExpression"
            && !t::flag(node, "computed")
            && t::field(node, "object").is_some_and(|o| t::ty(o) == "Identifier")
}

fn this_in_class_member(ancestors: &[Node<'_>]) -> bool {
    let Some(class_body) = ancestors.iter().position(|n| t::ty(n) == "ClassBody") else { return false };
    if ancestors.last().map(|n| t::ty(n)) != Some("ThisExpression") {
        return false;
    }
    for index in class_body + 1..ancestors.len() {
        let node = ancestors[index];
        if matches!(t::ty(node), "FunctionExpression" | "FunctionDeclaration" | "StaticBlock") {
            return true;
        }
        if t::ty(node) == "PropertyDefinition"
            && ancestors.get(index + 1).zip(t::field(node, "value")).is_some_and(|(next, value)| t::same(next, value))
        {
            return true;
        }
    }
    false
}

fn destructured_names(node: Node<'_>, parent: Option<Node<'_>>, grand: Option<Node<'_>>) -> Option<Vec<String>> {
    let parent = parent?;
    let pattern = if t::ty(parent) == "VariableDeclarator" && t::field(parent, "init").is_some_and(|i| t::same(i, node)) {
        t::field(parent, "id")
    } else if t::ty(parent) == "AssignmentExpression"
        && t::field(parent, "right").is_some_and(|r| t::same(r, node))
        && grand.is_some_and(|g| t::ty(g) == "ExpressionStatement")
    {
        t::field(parent, "left")
    } else {
        None
    }?;
    if t::ty(pattern) != "ObjectPattern" {
        return None;
    }
    let names: Vec<String> = t::items(pattern, "properties")
        .iter()
        .filter(|p| {
            t::ty(p) == "Property"
                && !t::flag(p, "computed")
                && t::field(p, "key").is_some_and(|k| t::ty(k) == "Identifier")
        })
        .map(|p| t::name(&p["key"]).to_owned())
        .collect();
    (names.len() == t::items(pattern, "properties").len()).then_some(names)
}

fn holder_of(
    ancestors: &[Node<'_>],
    lexical_names: &HashSet<String>,
    result: Option<(usize, usize)>,
) -> Option<String> {
    let statement = ancestors.get(2).copied()?;
    if t::ty(statement) == "FunctionDeclaration" {
        return t::field(statement, "id").map(|id| t::name(id).to_owned());
    }
    let is_result = result.is_some_and(|r| span(statement) == r);
    let a = if is_result { 6 } else { 4 };
    let assignment = ancestors.get(a - 1).copied();
    if !is_result && t::ty(statement) != "ExpressionStatement" {
        return None;
    }
    let assignment = assignment.filter(|u| {
        t::ty(u) == "AssignmentExpression"
            && u["operator"] == "="
            && ancestors.get(a).zip(t::field(u, "right")).is_some_and(|(x, r)| t::same(x, r))
    })?;
    let left = t::field(assignment, "left")?;
    let name = if t::ty(left) == "Identifier" {
        Some(t::name(left).to_owned())
    } else if t::ty(left) == "MemberExpression" && !t::flag(left, "computed") {
        let object = t::field(left, "object");
        let property = t::field(left, "property");
        match (object, property) {
            (Some(o), Some(p))
                if t::ty(p) == "Identifier"
                    && t::ty(o) == "Identifier"
                    && global_alias_root(t::name(o))
                    && !lexical_names.contains(t::name(o)) =>
            {
                Some(t::name(p).to_owned())
            }
            _ => None,
        }
    } else {
        None
    };
    for g in a..ancestors.len().saturating_sub(1) {
        let (h, y) = (ancestors[g], ancestors[g + 1]);
        if t::is_function(h) || t::ty(h) == "PropertyDefinition" {
            return if t::is_function(h) || t::field(h, "value").is_some_and(|v| t::same(y, v)) { name } else { None };
        }
        let ok = matches!(t::ty(h), "ObjectExpression" | "ArrayExpression")
            || matches!(t::ty(h), "Property" | "MethodDefinition") && t::field(h, "value").is_some_and(|v| t::same(y, v))
            || t::ty(h) == "ClassExpression"
                && t::field(h, "body").is_some_and(|b| t::same(y, b))
                && t::field(h, "superClass").map_or(true, is_value_reference)
            || t::ty(h) == "ClassBody"
                && t::items(h, "body").iter().all(|c| {
                    t::ty(c) != "StaticBlock"
                        && (!t::flag(c, "computed") || t::field(c, "key").is_some_and(is_value_reference))
                        && (t::ty(c) == "MethodDefinition"
                            || !t::flag(c, "static")
                            || t::field(c, "value").map_or(true, |v| t::ty(v) == "Literal"))
                });
        if !ok {
            return None;
        }
    }
    None
}

fn reachability(uses: &[Use]) -> HashMap<String, f64> {
    let mut by_holder: HashMap<Option<&str>, Vec<&Use>> = HashMap::new();
    for u in uses.iter().filter(|u| !u.is_target) {
        by_holder.entry(u.holder.as_deref()).or_default().push(u);
    }
    let mut reached: HashMap<String, f64> = HashMap::new();
    let mut direct: Vec<&Use> = by_holder.get(&None).cloned().unwrap_or_default();
    direct.sort_by(|a, b| a.at.total_cmp(&b.at));
    for use_ in direct {
        let mut stack = vec![use_.name.clone()];
        while let Some(name) = stack.pop() {
            if reached.contains_key(&name) {
                continue;
            }
            reached.insert(name.clone(), use_.at);
            for used in by_holder.get(&Some(name.as_str())).into_iter().flatten() {
                stack.push(used.name.clone());
            }
            if name == WILDCARD {
                for holder in by_holder.keys() {
                    stack.push(holder.map_or_else(|| WILDCARD.to_owned(), str::to_owned));
                }
            }
        }
    }
    reached
}

fn refusal_eval(name: &str) -> String {
    format!("it declares the function {name} in a block that contains a call of eval. REPL can't run eval. Remove the call, or declare the function outside the block.")
}

fn refusal_block_function(name: &str) -> String {
    format!("it declares the function {name} in a block and uses that name outside the block, where REPL may not give it the function. Declare it outside the block, or use another name.")
}

fn refusal_early(name: &str, holder: Option<&str>) -> String {
    let through = holder.map_or_else(String::new, |h| format!(", through {h}"));
    format!("it may use {name} before the line that declares it has finished{through}. JavaScript throws if it does, and REPL would not. Move the declaration up. If its value uses {name} itself, write `let {name};` first and then assign. To keep an earlier script's {name}, assign with no const or let.")
}

pub(super) fn check(inputs: &Inputs<'_>, helper: &dyn Fn(&str) -> bool) -> Result<(), String> {
    let wrapper = inputs.wrapper;
    let body = t::field(wrapper, "body");
    let scopes = Scopes::build(inputs.tree);
    let mut by_name: HashMap<&str, &Lexical<'_>> = HashMap::new();
    for lexical in &inputs.lexicals {
        for name in &lexical.names {
            by_name.insert(name.as_str(), lexical);
        }
    }
    let mut aliases: HashSet<String> = HashSet::new();
    let mut alias_roots: HashSet<*const Value> = HashSet::new();
    for lexical in &inputs.lexicals {
        let Some(assignment) = lexical.assignment else { continue };
        if !lexical.is_const || t::ty(assignment) != "AssignmentExpression" {
            continue;
        }
        let (Some(left), Some(right)) = (t::field(assignment, "left"), t::field(assignment, "right")) else { continue };
        if t::ty(left) == "Identifier"
            && t::ty(right) == "Identifier"
            && global_alias_root(t::name(right))
            && !by_name.contains_key(t::name(right))
        {
            aliases.insert(t::name(left).to_owned());
            alias_roots.insert(right as *const Value);
        }
    }
    let is_alias = |name: &str| global_alias_root(name) || aliases.contains(name);

    // Inner scopes that declare each name (not the program, wrapper or its body).
    let mut declaring: HashMap<String, Vec<Node<'_>>> = HashMap::new();
    let mut scope_nodes: HashMap<*const Value, Node<'_>> = HashMap::new();
    t::full(inputs.tree, |node, _, _| {
        scope_nodes.insert(node as *const Value, node);
    });
    for (key, names) in scopes.iter() {
        let node = scope_nodes[&key];
        if t::same(node, inputs.tree) || t::same(node, wrapper) || body.is_some_and(|b| t::same(node, b)) {
            continue;
        }
        for name in names {
            let list = declaring.entry(name.clone()).or_default();
            if !list.iter().any(|n| t::same(n, node)) {
                list.push(node);
            }
        }
    }

    let mut head_names: HashMap<*const Value, HashSet<String>> = HashMap::new();
    let mut visible = |scope: Node<'_>, name: &str, at: usize| -> bool {
        if t::ty(scope) == "SwitchStatement" {
            return t::field(scope, "discriminant").map_or(true, |d| at >= t::end(d));
        }
        if !t::is_function(scope) || t::field(scope, "body").map_or(true, |b| at >= t::start(b)) {
            return true;
        }
        head_names
            .entry(scope as *const Value)
            .or_insert_with(|| {
                let mut names: HashSet<String> = t::field(scope, "id").map(|id| t::name(id).to_owned()).into_iter().collect();
                for param in t::items(scope, "params") {
                    names.extend(t::names_of(param));
                }
                names
            })
            .contains(name)
    };
    let shadowed = |visible: &mut dyn FnMut(Node<'_>, &str, usize) -> bool, name: &str, ancestors: &[Node<'_>]| -> bool {
        let empty: Vec<Node<'_>> = Vec::new();
        let scopes_of = declaring.get(name).unwrap_or(&empty);
        let at = ancestors.last().map_or(0, |n| t::start(n));
        let candidates: Vec<Node<'_>> =
            if scopes_of.len() < ancestors.len() { scopes_of.clone() } else { ancestors.to_vec() };
        candidates.iter().any(|&scope| {
            scopes_of.iter().any(|n| t::same(n, scope)) && at >= t::start(scope) && at < t::end(scope) && visible(scope, name, at)
        })
    };

    // First pass: class bodies, timers, block functions.
    let mut in_class = false;
    let mut timers: Vec<(usize, usize, usize)> = Vec::new();
    let mut block_scopes: HashMap<String, HashSet<*const Value>> = HashMap::new();
    let mut failure: Option<String> = None;
    t::full(wrapper, |node, ancestors, pattern| {
        if failure.is_some() {
            return;
        }
        match t::kind(node, pattern) {
            "ClassBody" => in_class = true,
            "CallExpression" => {
                let callee = t::field(node, "callee");
                let first = t::items(node, "arguments").first();
                if let (Some(callee), Some(first)) = (callee, first) {
                    if t::ty(callee) == "Identifier"
                        && timer(t::name(callee))
                        && t::is_function(first)
                        && !ancestors.iter().any(|a| !t::same(a, wrapper) && {
                            let ty = t::ty(a);
                            ty.contains("Function") || ty.contains("Class")
                        })
                    {
                        if let Some(top) = ancestors.get(2) {
                            timers.push((t::start(first), t::end(first), t::start(top)));
                        }
                    }
                }
            }
            "FunctionDeclaration" => {
                let n = ancestors.len();
                if n >= 3 {
                    let (grand, parent) = (ancestors[n - 3], ancestors[n - 2]);
                    if t::ty(parent) != "StaticBlock"
                        && !t::is_function(grand)
                        && !t::flag(node, "async")
                        && !t::flag(node, "generator")
                    {
                        failure = Some(refusal_eval(t::name(&node["id"])));
                    }
                }
            }
            "FunctionExpression" => {
                let parent = ancestors.len().checked_sub(2).map(|i| ancestors[i]);
                if inputs.block_functions.contains(&span(node))
                    && !t::flag(node, "async")
                    && !t::flag(node, "generator")
                {
                    if let Some(parent) = parent {
                        if t::ty(parent) == "VariableDeclarator" {
                            if let Some(id) = t::field(parent, "id").filter(|id| t::ty(id) == "Identifier") {
                                let scope = t::scope_of(ancestors);
                                let top_declared = by_name.contains_key(t::name(id));
                                if scope.map_or(true, |s| !t::same(s, wrapper)) || !top_declared {
                                    if let Some(scope) = scope {
                                        block_scopes.entry(t::name(id).to_owned()).or_default().insert(scope as *const Value);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    });
    if let Some(message) = failure {
        return Err(message);
    }

    let mut bindings: HashMap<String, Binding<'_>> = HashMap::new();
    for lexical in &inputs.lexicals {
        if let Some(assignment) = lexical.assignment.filter(|a| t::ty(a) == "AssignmentExpression") {
            binding_targets(t::field(assignment, "left"), &[], &mut bindings);
        }
    }
    let mut uses: Vec<Use> = Vec::new();
    let mut escaped: Vec<usize> = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut timer_assigned = false;
    let mut positions: Vec<usize> = Vec::new();
    let mut failure: Option<String> = None;
    let result_span = inputs.result;

    let lexical_names: HashSet<String> = by_name.keys().map(|k| (*k).to_owned()).collect();
    let push = |uses: &mut Vec<Use>, name: &str, ancestors: &[Node<'_>], is_target: bool, may_be_early: bool| {
        let at = ancestors.last().map_or(0, |n| t::start(n));
        let timer_at = timers.iter().find(|(s, e, _)| at >= *s && at < *e).map(|(_, _, top)| *top);
        uses.push(Use {
            name: name.to_owned(),
            at: at as f64,
            holder: holder_of(ancestors, &lexical_names, result_span),
            timer_at,
            is_target,
            may_be_early,
        });
    };

    let member_use = |uses: &mut Vec<Use>,
                          escaped: &mut Vec<usize>,
                          seen_names: &mut HashSet<String>,
                          ancestors: &[Node<'_>]| {
        let n = ancestors.len();
        let node = ancestors[n - 1];
        let parent = n.checked_sub(2).map(|i| ancestors[i]);
        let grand = n.checked_sub(3).map(|i| ancestors[i]);
        if parent.is_some_and(|p| t::ty(p) == "CallExpression") && t::ty(node) == "Super" {
            return;
        }
        let plain = |name: &str| !is_alias(name) && name != WILDCARD && !is_object_prototype_member(name);
        if let Some(names) = destructured_names(node, parent, grand) {
            if names.iter().all(|n| plain(n)) {
                for name in names {
                    seen_names.insert(name.clone());
                    push(uses, &name, ancestors, false, true);
                }
                return;
            }
        }
        let member = parent.filter(|p| {
            t::ty(p) == "MemberExpression"
                && t::field(p, "object").is_some_and(|o| t::same(o, node))
                && !t::flag(p, "computed")
                && t::field(p, "property").is_some_and(|prop| t::ty(prop) == "Identifier")
        });
        let property = member.map_or(WILDCARD.to_owned(), |p| t::name(&p["property"]).to_owned());
        let named = plain(&property) && t::ty(node) != "Super";
        let grand_ty = grand.map_or("", |g| t::ty(g));
        let callee_is_parent = grand
            .and_then(|g| t::field(g, "callee"))
            .zip(parent)
            .is_some_and(|(callee, parent)| t::same(callee, parent));
        if grand_ty == "CallExpression" && callee_is_parent
            || grand_ty.starts_with("Tagged")
            || grand_ty.starts_with("Chain")
        {
            escaped.push(uses.len());
        } else if !named || grand_ty != "CallExpression" {
            seen_names.insert(property.clone());
        }
        let target = named
            && !timer(&property)
            && grand_ty == "AssignmentExpression"
            && grand.is_some_and(|g| {
                g["operator"] == "="
                    && t::field(g, "left").zip(parent).is_some_and(|(left, parent)| t::same(left, parent))
            });
        push(uses, if named { &property } else { WILDCARD }, ancestors, target, true);
    };

    let ready_of = |name: &str| by_name.get(name).map_or(-1.0, |l| l.ready_at);
    t::full(wrapper, |node, ancestors, pattern| {
        if failure.is_some() {
            return;
        }
        let n = ancestors.len();
        match t::kind(node, pattern) {
            "Identifier" | "VariablePattern" => {
                let name = t::name(node);
                let parent = n.checked_sub(2).map(|i| ancestors[i]);
                let in_for = pattern || parent.is_some_and(|p| t::ty(p).starts_with("For"));
                timer_assigned |= in_for && timer(name);
                let block_set = block_scopes.get(name);
                let found = block_set.and_then(|set| {
                    (0..n).rev().find(|&i| {
                        let scope = ancestors[i];
                        set.contains(&(scope as *const Value))
                            || scopes.get(scope).is_some_and(|names| names.contains(name))
                                && visible(scope, name, t::start(node))
                                && !(i > 0 && set.contains(&(ancestors[i - 1] as *const Value)))
                    })
                });
                if let (Some(set), Some(i)) = (block_set, found) {
                    if set.contains(&(ancestors[i] as *const Value)) {
                        failure = Some(refusal_block_function(name));
                        return;
                    }
                }
                if ancestors.get(2).is_some_and(|s| inputs.copies.contains(&span(s)))
                    || shadowed(&mut visible, name, ancestors)
                {
                    return;
                }
                if in_for && parent.map_or(true, |p| t::ty(p) != "FunctionDeclaration") {
                    seen_names.insert(name.to_owned());
                }
                let declared = by_name.get(name).and_then(|l| l.assignment);
                let in_own_target = declared.is_some_and(|a| {
                    t::ty(a) == "AssignmentExpression"
                        && t::field(a, "left").is_some_and(|l| t::start(node) >= t::start(l) && t::end(node) <= t::end(l))
                });
                let binding = bindings.get(name);
                if binding.is_some_and(|b| t::same(b.node, node)) {
                    return;
                }
                if pattern && parent.is_some_and(|p| t::ty(p) == "FunctionDeclaration") {
                    return;
                }
                if is_alias(name) && !alias_roots.contains(&(node as *const Value)) {
                    member_use(&mut uses, &mut escaped, &mut seen_names, ancestors);
                }
                if name == "__proto__" {
                    push(&mut uses, WILDCARD, ancestors, false, true);
                }
                let parent_ty = parent.map_or("", |p| t::ty(p));
                let is_target = pattern
                    && n == 5
                    && parent.is_some_and(|p| t::ty(p) == "AssignmentExpression" && p["operator"] == "=");
                let early = in_own_target && after_own_binding(t::start(node), binding)
                    || helper(name)
                        && declared.is_some()
                        && !in_for
                        && parent_ty != "UpdateExpression"
                        && !ancestors.iter().any(|a| {
                            let ty = t::ty(a);
                            !t::same(a, wrapper) && (ty.contains("Function") || ty.contains("Class") || ty.contains("Try"))
                        });
                push(&mut uses, name, ancestors, is_target, early);
            }
            "ThisExpression" | "Super" => {
                let skip = ancestors.get(2).is_some_and(|s| inputs.copies.contains(&span(s))) || in_class && this_in_class_member(ancestors);
                if !skip {
                    member_use(&mut uses, &mut escaped, &mut seen_names, ancestors);
                }
            }
            "AwaitExpression" | "ReturnStatement" => record_position(node, ancestors, wrapper, result_span, &mut positions),
            "ForOfStatement" if t::flag(node, "await") => record_position(node, ancestors, wrapper, result_span, &mut positions),
            _ => {}
        }
    });
    if let Some(message) = failure {
        return Err(message);
    }
    for &index in &escaped {
        let use_ = &mut uses[index];
        if seen_names.contains(&use_.name) {
            use_.name = WILDCARD.to_owned();
        }
    }
    let precise_timers = !timer_assigned
        && !uses.iter().any(|u| u.name == WILDCARD || u.may_be_early && timer(&u.name));
    positions.sort_unstable();
    if precise_timers {
        let mut cursor = 0usize;
        for use_ in uses.iter_mut() {
            if let Some(timer_at) = use_.timer_at {
                while positions.get(cursor).is_some_and(|p| *p < timer_at) {
                    cursor += 1;
                }
                use_.at = positions.get(cursor).map_or(f64::INFINITY, |p| *p as f64);
            }
        }
    }
    let reached = reachability(&uses);
    let body_names = body.and_then(|b| scopes.get(b));
    for use_ in &uses {
        let ready = ready_of(&use_.name);
        if use_.may_be_early {
            continue;
        }
        let in_body = use_.holder.as_deref().is_some_and(|h| body_names.is_some_and(|names| names.contains(h)));
        if !(use_.at < ready || in_body) {
            continue;
        }
        let holder_ok = match use_.holder.as_deref() {
            None => true,
            Some(holder) => reached.get(holder).copied().unwrap_or(f64::INFINITY) < ready,
        };
        if holder_ok {
            return Err(refusal_early(&use_.name, use_.holder.as_deref()));
        }
    }
    Ok(())
}

fn is_object_prototype_member(name: &str) -> bool {
    matches!(
        name,
        "constructor" | "hasOwnProperty" | "isPrototypeOf" | "propertyIsEnumerable" | "toLocaleString" | "toString"
            | "valueOf" | "__proto__" | "__defineGetter__" | "__defineSetter__" | "__lookupGetter__" | "__lookupSetter__"
    )
}

fn record_position(
    node: Node<'_>,
    ancestors: &[Node<'_>],
    wrapper: Node<'_>,
    result: Option<(usize, usize)>,
    positions: &mut Vec<usize>,
) {
    if result.is_some_and(|r| span(node) == r) {
        return;
    }
    let nearest = ancestors.iter().rev().find(|a| t::is_function(a));
    if nearest.is_some_and(|f| t::same(f, wrapper)) {
        positions.push(t::start(node));
    }
}
