use std::collections::HashSet;

use super::estree::{self as t, Node, Scopes};

fn label_message(name: &str) -> String {
    format!("it declares the function {name} right after a label, or in an if with no braces. Remove the label or add the braces. To return an object, put it in parentheses.")
}

pub(super) fn block_functions(
    code: &str,
    program: Option<Node<'_>>,
    earlier: &HashSet<String>,
    own: &HashSet<String>,
    helper: &dyn Fn(&str) -> bool,
) -> Result<Option<String>, String> {
    let Some(program) = program else { return Ok(None) };
    if !code.contains("function") {
        return Ok(None);
    }
    let strict = t::items(program, "body")
        .iter()
        .any(|s| s.get("directive").and_then(|d| d.as_str()) == Some("use strict"));
    if strict {
        return Ok(None);
    }
    let mut scopes = Scopes::build(program);
    t::full(program, |node, ancestors, _| {
        if t::ty(node) == "SwitchCase" {
            let holder = ancestors.len().checked_sub(2).map(|i| ancestors[i]);
            let names: Vec<String> = scopes.get(node).map(|s| s.iter().cloned().collect()).unwrap_or_default();
            if let Some(holder) = holder {
                scopes.entry(holder).extend(names);
            }
        }
    });
    let mut edits: Vec<(usize, String)> = Vec::new();
    let mut failure: Option<String> = None;
    t::full(program, |node, ancestors, _| {
        if failure.is_some() || t::ty(node) != "FunctionDeclaration" {
            return;
        }
        let name = t::name(&node["id"]).to_owned();
        let n = ancestors.len();
        let parent = n.checked_sub(2).map(|i| ancestors[i]);
        let Some(parent) = parent else { return };
        if t::flag(node, "async")
            || t::flag(node, "generator")
            || t::same(parent, program)
            || t::ty(parent) == "SwitchCase"
            || !t::scope_of(ancestors).is_some_and(|s| t::same(s, program))
        {
            return;
        }
        if t::ty(parent) != "BlockStatement" {
            failure = Some(label_message(&name));
            return;
        }
        if own.contains(&name) {
            return;
        }
        if ancestors[1..n.saturating_sub(2)].iter().any(|a| scopes.get(a).is_some_and(|s| s.contains(&name))) {
            failure = Some(format!("it declares the function {name} in a block, and a block, loop or catch around it declares {name} too. Use another name."));
            return;
        }
        edits.push((t::start(ancestors[1]), format!("var {name};")));
        if helper(&name) {
            return;
        }
        if earlier.contains(&name) {
            failure = Some(format!("it declares the function {name} in a block, and an earlier script declared {name} with let, const or class. Write `const {name} = function \u{2026}` in the block, or use another name."));
            return;
        }
        edits.push((t::end(node), format!("this.{name}={name};")));
    });
    if let Some(message) = failure {
        return Err(message);
    }
    if edits.is_empty() {
        return Ok(None);
    }
    edits.sort_by_key(|(at, _)| *at);
    let mut adjusted = String::new();
    let mut cursor = 0;
    for (at, text) in &edits {
        adjusted.push_str(&code[cursor..*at]);
        adjusted.push_str(text);
        cursor = *at;
    }
    adjusted.push_str(&code[cursor..]);
    Ok(Some(adjusted))
}
