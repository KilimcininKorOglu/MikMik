use std::collections::HashSet;

use super::estree::{self as t, Node, Scopes};
use super::{GlobalDescriptor, RuntimeFacts, TransformMeta};

const LOCKED: &str = " can't be declared, because an earlier script locked a global of that name. Nothing in this script ran. Use another name.";

fn unset_message(name: &str) -> String {
    format!("ReferenceError: {name} has no value. An earlier script declared it but ended before setting it. Nothing in this script ran. Set {name} first.")
}

fn pending_message(name: &str) -> String {
    format!("ReferenceError: {name} has no value yet. A script that is still running declares it and has not set it. Nothing in this script ran. Wait for that script to end, or use another name.")
}

fn has_value(facts: &RuntimeFacts, name: &str) -> bool {
    matches!(facts.descriptors.get(name), Some(GlobalDescriptor::Defined | GlobalDescriptor::Getter | GlobalDescriptor::Locked))
}

pub(super) fn first_refusal(tree: Node<'_>, meta: &TransformMeta, facts: &RuntimeFacts) -> Option<String> {
    let unset: Vec<&String> = facts.unset.iter().collect();
    let mut pending: HashSet<String> = HashSet::new();
    for script in facts.scripts.values() {
        pending.extend(script.names_not_set_yet(&facts.unset));
    }
    let mut guards: Vec<(String, bool)> = Vec::new();
    if !unset.is_empty() {
        let mut read: HashSet<String> = HashSet::new();
        let mut written: HashSet<String> = HashSet::new();
        let mut typeof_or_member: HashSet<String> = HashSet::new();
        let mut escaped = false;
        let note = |parent: Option<Node<'_>>, escaped: &mut bool, set: &mut HashSet<String>| {
            match parent {
                Some(p) if t::ty(p) == "MemberExpression"
                    && !t::flag(p, "computed")
                    && t::field(p, "property").is_some_and(|prop| t::ty(prop) == "Identifier") =>
                {
                    set.insert(t::name(&p["property"]).to_owned());
                }
                _ => *escaped = true,
            }
        };
        t::full(tree, |node, ancestors, pattern| {
            let n = ancestors.len();
            let parent = n.checked_sub(2).map(|i| ancestors[i]);
            match t::kind(node, pattern) {
                "Identifier" => {
                    let for_target = parent.is_some_and(|p| {
                        matches!(t::ty(p), "ForOfStatement" | "ForInStatement")
                            && t::field(p, "left").is_some_and(|l| t::same(l, node))
                    });
                    let is_typeof = parent.is_some_and(|p| t::ty(p) == "UnaryExpression" && p["operator"] == "typeof");
                    let set = if for_target { &mut written } else if is_typeof { &mut typeof_or_member } else { &mut read };
                    set.insert(t::name(node).to_owned());
                    if matches!(t::name(node), "self" | "globalThis") {
                        note(parent, &mut escaped, &mut typeof_or_member);
                    }
                }
                "ThisExpression" => {
                    if !ancestors.iter().any(|a| {
                        let ty = t::ty(a);
                        ty.starts_with("Function") || ty.starts_with("Class")
                    }) {
                        note(parent, &mut escaped, &mut typeof_or_member);
                    }
                }
                "VariablePattern" => {
                    let compound = parent.is_some_and(|p| {
                        t::ty(p) == "AssignmentExpression" && !matches!(p["operator"].as_str(), Some("=" | "??=" | "||="))
                    });
                    (if compound { &mut read } else { &mut written }).insert(t::name(node).to_owned());
                }
                _ => {}
            }
        });
        for name in unset {
            if !escaped && read.contains(name.as_str()) && !written.contains(name.as_str()) && !typeof_or_member.contains(name.as_str()) {
                guards.push((name.clone(), false));
            }
        }
    }
    if !pending.is_empty() {
        let scopes = Scopes::build(tree);
        let mut seen: Vec<String> = Vec::new();
        t::full(tree, |node, ancestors, _| {
            if t::ty(node) != "Identifier" || !pending.contains(t::name(node)) || seen.iter().any(|s| s == t::name(node)) {
                return;
            }
            let name = t::name(node);
            let shadowed = ancestors.iter().any(|scope| {
                scopes.get(scope).is_some_and(|names| names.contains(name)) && head_visible(scope, name, t::start(node))
            });
            if !shadowed {
                seen.push(name.to_owned());
            }
        });
        for name in seen {
            match guards.iter_mut().find(|(n, _)| *n == name) {
                Some(slot) => slot.1 = true,
                None => guards.push((name, true)),
            }
        }
    }
    for (name, is_pending) in &guards {
        if !has_value(facts, name) {
            return Some(if *is_pending { pending_message(name) } else { unset_message(name) });
        }
    }
    meta.outer_declarations.iter().find(|name| facts.descriptors.get(*name) == Some(&GlobalDescriptor::Locked)).map(|name| format!("TypeError: {name}{LOCKED}"))
}

fn head_visible(scope: Node<'_>, name: &str, at: usize) -> bool {
    if t::ty(scope) == "SwitchStatement" {
        return t::field(scope, "discriminant").map_or(true, |d| at >= t::end(d));
    }
    if !t::is_function(scope) || t::field(scope, "body").map_or(true, |b| at >= t::start(b)) {
        return true;
    }
    t::field(scope, "id").is_some_and(|id| t::name(id) == name)
        || t::items(scope, "params").iter().any(|p| t::names_of(p).iter().any(|n| n == name))
}
