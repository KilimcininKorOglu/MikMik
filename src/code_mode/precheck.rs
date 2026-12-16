use std::collections::{BTreeMap, HashMap, HashSet};

use indexmap::IndexSet;

use super::realm::Verdict;
use super::transform::{transform, Bindings};

#[path = "precheck/adjust.rs"]
mod adjust;
#[path = "precheck/correspondence.rs"]
mod correspondence;
#[path = "precheck/estree.rs"]
mod estree;
#[path = "precheck/guards.rs"]
mod guards;
#[path = "precheck/lexical.rs"]
mod lexical;
#[path = "precheck/overwrite.rs"]
mod overwrite;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug)]
pub struct Lexical {
    pub target: Span,
    pub names: Vec<String>,
    pub assignment: Option<Span>,
    pub ready_at: usize,
    pub is_const: bool,
}

#[derive(Clone, Debug, Default)]
pub struct StatementFacts {
    pub assigned: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct TransformMeta {
    pub code: String,
    pub wrapper: Span,
    pub wrapper_body: Span,
    pub result: Option<Span>,
    pub lexicals: Vec<Lexical>,
    pub copies: Vec<Span>,
    pub block_functions: Vec<Span>,
    pub statements: Vec<StatementFacts>,
    pub outer_declarations: Vec<String>,
    pub kept_helpers: Vec<String>,
    pub bare: Vec<String>,
    pub usable_from: HashMap<String, usize>,
    pub bindings: Bindings,
    pub store: String,
    pub lenient: Option<(String, usize)>,
    pub resets: Vec<Span>,
    pub statement_text: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GlobalDescriptor {
    Absent,
    Undefined,
    Defined,
    Getter,
    Locked,
}

#[derive(Clone, Debug, Default)]
pub struct ScriptProgress {
    pub started: bool,
    pub reached: Option<usize>,
    pub returned: bool,
    pub statements: Vec<StatementFacts>,
    pub bare: Vec<String>,
    pub usable_from: HashMap<String, usize>,
}

#[derive(Clone, Debug, Default)]
pub struct RuntimeFacts {
    pub earlier_lexicals: HashSet<String>,
    pub descriptors: HashMap<String, GlobalDescriptor>,
    pub unset: IndexSet<String>,
    pub scripts: BTreeMap<u64, ScriptProgress>,
    pub global_names: HashSet<String>,
    pub helper_names: HashSet<String>,
}

impl ScriptProgress {
    fn partition(&self) -> (HashSet<&str>, Vec<&str>) {
        if !self.started {
            return (HashSet::new(), Vec::new());
        }
        let count = self.reached.unwrap_or(0).saturating_add(usize::from(self.returned));
        let mut done: HashSet<&str> = self.statements.iter().take(count)
            .flat_map(|s| s.assigned.iter().map(String::as_str)).collect();
        if self.returned {
            done.extend(self.bare.iter().map(String::as_str));
        }
        let mut not_set: Vec<&str> = Vec::new();
        for name in self.statements.iter().skip(count).flat_map(|s| s.assigned.iter().map(String::as_str)) {
            if !done.contains(name) && !not_set.contains(&name) {
                not_set.push(name);
            }
        }
        (done, not_set)
    }

    pub fn names_not_set_yet(&self, unset: &IndexSet<String>) -> HashSet<String> {
        if !self.started {
            return HashSet::new();
        }
        let (_, not_set) = self.partition();
        not_set.into_iter().chain(self.bare.iter().map(String::as_str))
            .filter(|name| self.reached.map_or(true, |i| {
                i < self.usable_from.get(*name).copied().unwrap_or(usize::MAX)
            }) || unset.contains(*name))
            .map(str::to_owned).collect()
    }
}

impl RuntimeFacts {
    pub fn track(&mut self, id: u64, meta: &TransformMeta, protect_unset: bool) {
        let declared: HashSet<&str> = meta.outer_declarations.iter().map(String::as_str).collect();
        let statements = meta.statements.iter().map(|statement| StatementFacts {
            assigned: statement.assigned.iter().filter(|name| {
                declared.contains(name.as_str()) || (protect_unset && self.unset.contains(*name))
            }).cloned().collect(),
        }).collect();
        self.scripts.insert(id, ScriptProgress {
            statements,
            bare: meta.bare.clone(),
            usable_from: meta.usable_from.clone(),
            ..Default::default()
        });
    }

    pub fn finish(&mut self, id: u64) -> Option<ScriptProgress> {
        let script = self.scripts.remove(&id)?;
        let (done, not_set) = script.partition();
        for name in done { self.unset.shift_remove(name); }
        self.unset.extend(not_set.into_iter().map(str::to_owned));
        Some(script)
    }

    pub fn maybe_unset(&self) -> HashSet<String> {
        let mut result: HashSet<String> = self.unset.iter().cloned().collect();
        for script in self.scripts.values() {
            result.extend(script.names_not_set_yet(&self.unset));
        }
        result
    }
}

pub fn check(code: &str, meta: &TransformMeta, facts: &RuntimeFacts) -> Verdict {
    let program = estree::parse_submission(code);
    let helper = |name: &str| facts.helper_names.contains(name);
    let own: HashSet<String> = meta.lexicals.iter().flat_map(|l| l.names.iter().cloned()).collect();
    if let Some(message) = correspondence::refusal(code, meta, program.as_ref()) {
        return Verdict::Refuse(message);
    }
    let adjusted = match adjust::block_functions(code, program.as_ref(), &facts.earlier_lexicals, &own, &helper) {
        Ok(adjusted) => adjusted,
        Err(message) => return Verdict::Refuse(correspondence::refusal_text(&message)),
    };
    let mut adjusted_program = None;
    let rerun = match adjusted {
        None => None,
        Some(source) => match transform(&source, &meta.bindings, &meta.store) {
            Ok(transformed) => {
                adjusted_program = estree::parse_submission(&source);
                if let Some(message) = correspondence::refusal(&source, &transformed.meta, adjusted_program.as_ref()) {
                    return Verdict::Refuse(message);
                }
                Some(transformed)
            }
            Err(error) => return Verdict::Refuse(error.message),
        },
    };
    let final_meta = rerun.as_ref().map_or(meta, |transformed| &transformed.meta);
    let final_program = if rerun.is_some() { adjusted_program.as_ref() } else { program.as_ref() };
    if let Some(message) = final_program.and_then(correspondence::function_in_eval_block) {
        return Verdict::Refuse(message);
    }
    if let Some(tree) = estree::parse_script(&final_meta.code) {
        let earlier_tree = if final_meta.resets.is_empty() {
            None
        } else {
            let mut earlier_code = final_meta.code.clone().into_bytes();
            for span in &final_meta.resets {
                earlier_code[span.start..span.end].fill(b' ');
            }
            String::from_utf8(earlier_code).ok().and_then(|code| estree::parse_script(&code))
        };
        if let Err(message) = lexical_check(earlier_tree.as_ref().unwrap_or(&tree), final_meta, &helper) {
            return Verdict::Refuse(correspondence::refusal_text(&message));
        }
        if let Some(message) = overwrite::check(&tree, final_meta, &|name: &str| facts.global_names.contains(name)) {
            return Verdict::Refuse(message);
        }
        if let Some(thrown) = guards::first_refusal(&tree, final_meta, facts) {
            return Verdict::Refuse(thrown);
        }
    }
    match rerun {
        Some(transformed) => Verdict::Adjust { source: transformed.source },
        None => Verdict::Run,
    }
}

pub fn adjusted_original(code: &str, meta: &TransformMeta, facts: &RuntimeFacts) -> Result<Option<String>, String> {
    let program = estree::parse_submission(code);
    let own: HashSet<String> = meta.lexicals.iter().flat_map(|l| l.names.iter().cloned()).collect();
    adjust::block_functions(code, program.as_ref(), &facts.earlier_lexicals, &own, &|name: &str| facts.helper_names.contains(name))
}

fn lexical_check(tree: &serde_json::Value, meta: &TransformMeta, helper: &dyn Fn(&str) -> bool) -> Result<(), String> {
    let Some(wrapper) = lexical::find_wrapper(tree) else { return Ok(()) };
    let mut assignments: HashMap<(usize, usize), &serde_json::Value> = HashMap::new();
    estree::full(tree, |node, _, _| {
        if estree::ty(node) == "AssignmentExpression" {
            assignments.insert((estree::start(node), estree::end(node)), node);
        }
    });
    let lexicals = meta.lexicals.iter().map(|l| lexical::Lexical {
        names: l.names.clone(),
        is_const: l.is_const,
        assignment: l.assignment.and_then(|a| assignments.get(&(a.start, a.end)).copied()),
        ready_at: if l.ready_at == usize::MAX { f64::INFINITY } else { l.ready_at as f64 },
    }).collect();
    let spans = |list: &[Span]| list.iter().map(|s| (s.start, s.end)).collect::<HashSet<_>>();
    lexical::check(&lexical::Inputs {
        tree,
        wrapper,
        lexicals,
        copies: spans(&meta.copies),
        block_functions: spans(&meta.block_functions),
        result: meta.result.map(|s| (s.start, s.end)),
    }, helper)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn statement(names: &[&str]) -> StatementFacts {
        StatementFacts { assigned: names.iter().map(|name| (*name).to_owned()).collect() }
    }

    #[test]
    fn failed_script_preserves_only_writes_not_reached() {
        let mut facts = RuntimeFacts::default();
        facts.scripts.insert(0, ScriptProgress {
            started: true, reached: Some(1),
            statements: vec![statement(&["a"]), statement(&["b"]), statement(&["a", "c"])],
            ..Default::default()
        });
        facts.finish(0);
        assert_eq!(facts.unset.iter().collect::<Vec<_>>(), ["b", "c"]);
    }

    #[test]
    fn successful_later_write_clears_failed_name() {
        let mut facts = RuntimeFacts::default();
        facts.unset.insert("x".into());
        facts.scripts.insert(1, ScriptProgress {
            started: true, reached: Some(0), returned: true,
            statements: vec![statement(&["x"])], ..Default::default()
        });
        facts.finish(1);
        assert!(facts.unset.is_empty());
    }

    #[test]
    fn pending_bare_name_becomes_usable_at_marker() {
        let mut script = ScriptProgress {
            started: true, reached: Some(0), bare: vec!["x".into()],
            usable_from: HashMap::from([("x".into(), 1)]), ..Default::default()
        };
        assert!(script.names_not_set_yet(&IndexSet::new()).contains("x"));
        script.reached = Some(1);
        assert!(!script.names_not_set_yet(&IndexSet::new()).contains("x"));
        assert!(script.names_not_set_yet(&IndexSet::from(["x".to_owned()])).contains("x"));
    }

    #[test]
    fn unstarted_script_does_not_mark_names_failed() {
        let mut facts = RuntimeFacts::default();
        facts.scripts.insert(0, ScriptProgress {
            statements: vec![statement(&["x"])], ..Default::default()
        });
        assert!(facts.maybe_unset().is_empty());
        facts.finish(0);
        assert!(facts.unset.is_empty());
    }

    fn verdict(code: &str, facts: &RuntimeFacts) -> Verdict {
        let transformed = transform(code, &Bindings::default(), "__progress").expect("transforms");
        check(code, &transformed.meta, facts)
    }

    fn refusal(code: &str, facts: &RuntimeFacts) -> Option<String> {
        match verdict(code, facts) {
            Verdict::Refuse(message) => Some(message),
            _ => None,
        }
    }

    #[test]
    fn use_before_the_declaration_has_finished_is_refused() {
        let facts = RuntimeFacts::default();
        let message = refusal("function f() { return x }\nf()\nlet x = 1", &facts).expect("refused");
        assert!(message.starts_with("The script did not run: it may use x before the line that declares it has finished, through f."), "{message}");
        assert!(refusal("function f() { return x }\nlet x = 1\nf()", &facts).is_none());
    }

    #[test]
    fn block_function_is_published_unless_an_earlier_script_declared_the_name() {
        let mut facts = RuntimeFacts::default();
        assert!(matches!(verdict("{ function f() { return 1 } }", &facts), Verdict::Adjust { .. }));
        facts.earlier_lexicals.insert("f".into());
        let message = refusal("{ function f() { return 1 } }", &facts).expect("refused");
        assert!(message.contains("an earlier script declared f with let, const or class"), "{message}");
    }

    #[test]
    fn script_reading_a_name_that_never_got_a_value_is_refused_until_it_has_one() {
        let mut facts = RuntimeFacts::default();
        facts.unset.insert("x".into());
        let message = refusal("x + 1", &facts).expect("refused");
        assert!(message.starts_with("ReferenceError: x has no value."), "{message}");
        assert!(refusal("x = 1; x", &facts).is_none());
        facts.descriptors.insert("x".into(), GlobalDescriptor::Defined);
        assert!(refusal("x + 1", &facts).is_none());
    }

    #[test]
    fn name_locked_by_an_earlier_script_cannot_be_declared() {
        let mut facts = RuntimeFacts::default();
        facts.descriptors.insert("z".into(), GlobalDescriptor::Locked);
        let message = refusal("var z = 1", &facts).expect("refused");
        assert!(message.starts_with("TypeError: z can't be declared"), "{message}");
    }

    #[test]
    fn bun_only_syntax_is_refused_as_not_run_as_written() {
        let message = refusal("function f() { 'use strict'; return this } f()", &RuntimeFacts::default()).expect("refused");
        assert!(message.contains("REPL would have run it differently from how it is written"), "{message}");
        assert!(message.ends_with("The first difference is near line 1."), "{message}");
    }
}
