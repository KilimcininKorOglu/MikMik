use super::estree::{self as t, Node, Scopes};
use super::TransformMeta;

fn message(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    let which = if quoted.len() == 1 {
        format!("{}, which is already a global here", quoted[0])
    } else {
        format!("{} and {}, which are already globals here", quoted[..quoted.len() - 1].join(", "), quoted[quoted.len() - 1])
    };
    format!("The script did not run: it would overwrite {which} (a helper, a tool or a JavaScript built-in). A top-level declaration (a function in a block counts), or an assignment to a name the script does not declare itself, writes the global and so changes it for every later script. Use another name, or declare it inside a function, where it stays local.")
}

struct Written<'a> {
    name: String,
    member: bool,
    scopes: Vec<Node<'a>>,
}

fn collect<'a>(target: Node<'a>, ancestors: &[Node<'a>], written: &mut Vec<Written<'a>>, is_global: &dyn Fn(&str) -> bool) {
    let (mut names, mut members) = (Vec::new(), Vec::new());
    t::pattern_names(target, &mut names, &mut Some(&mut members));
    for (list, member) in [(names, false), (members, true)] {
        for name in list {
            if is_global(&name) {
                written.push(Written { name, member, scopes: ancestors.to_vec() });
            }
        }
    }
}

pub(super) fn check(tree: Node<'_>, meta: &TransformMeta, is_global: &dyn Fn(&str) -> bool) -> Option<String> {
    let scopes = Scopes::build(tree);
    let mut written: Vec<Written<'_>> = Vec::new();
    t::full(tree, |node, ancestors, _| {
        let target = match t::ty(node) {
            "AssignmentExpression" => t::field(node, "left"),
            "UpdateExpression" => t::field(node, "argument"),
            "ForInStatement" | "ForOfStatement" => t::field(node, "left").filter(|l| t::ty(l) != "VariableDeclaration"),
            _ => None,
        };
        if let Some(target) = target {
            collect(target, ancestors, &mut written, is_global);
        }
    });
    let mut names: Vec<String> = meta.outer_declarations.iter().filter(|n| is_global(n)).cloned().collect();
    for entry in &written {
        let declared = if entry.member { "globalThis" } else { entry.name.as_str() };
        let shadowed = entry
            .scopes
            .iter()
            .any(|scope| !t::same(scope, tree) && scopes.get(scope).is_some_and(|set| set.contains(declared)));
        if !shadowed && !names.contains(&entry.name) {
            names.push(entry.name.clone());
        }
    }
    (!names.is_empty()).then(|| message(&names))
}
