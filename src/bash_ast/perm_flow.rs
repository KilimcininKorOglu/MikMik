use super::analyze::{self, Cmd, Opts, Outcome, Redirect};
use super::jsre::lre;
use super::perm::*;
use super::perm_kvn::{eme, lyt};
use super::readonly;
use super::rm::{self, f0e, sub};
use super::rules;
use super::suggest;
use super::N;
use serde_json::Value;

pub const MULTI_CD: &str = "Multiple directory changes in one command require approval for clarity";
pub const CD_GIT: &str = super::CD_GIT_REASON;
pub const GIT_INIT: &str = "This command creates git repository structure files (HEAD/objects/refs/hooks) and then runs git, which can execute hooks/fsmonitor from the created files.";
pub const SHELL_OPERATORS: &str = "This command uses shell operators that require approval for safety";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reading {
    Read,
    Refused,
}

pub fn check(env: &Env, command: &str) -> Perm {
    super::jsre::checked(|| check_inner(env, command)).unwrap_or_else(|_| {
        let mut denial = Perm::new(B::Deny, crate::permissions::UNFINISHED_CHECK_MSG);
        denial.suggestions = Some(Vec::new());
        denial
    })
}

fn check_inner(env: &Env, command: &str) -> Perm {
    super::parser::with_ctx(|c| c.no_misreading = true, || {
        super::inline_shell::top_level(command, || {
            let result = dme(env, command);
            let result = refine_unreadable_removal(env, command, &result).unwrap_or(result);
            assigned_values(command, result)
        })
    })
}

fn dme(env: &Env, command: &str) -> Perm {
    let te = x0e(env, command, None, 0);
    if te.b != B::Allow || !command.contains('&') {
        return te;
    }
    if let Some(t) = root_of(command) {
        if !background_operator(&t) {
            return te;
        }
    }
    let reason = "This command uses the `&` background operator, which defers execution past approval-time safety checks. Approve only if you trust it.";
    let mut p = Perm::new(B::Ask, reason);
    p.reason = Some(Reason::Safety { reason: reason.to_string(), approvable: false, breaker: Some("backgroundOperator".into()), also: vec![], removal_rule: None });
    p
}

// Retry only an existing generic Ask. A rewritten command is never run or used to grant permission.
fn refine_unreadable_removal(env: &Env, command: &str, result: &Perm) -> Option<Perm> {
    if result.b != B::Ask
        || !matches!(&result.reason, Some(Reason::Other { miss: Some("too-complex" | "semantics"), .. }))
        || command.len() > 10_000
        || !rm_word(command)
    {
        return None;
    }
    let root = root_of(command)?;
    if command.contains("PWD") || command.contains("pwd") {
        if let Some(rewritten) = static_cwd_copy(&root, command, &env.cwd) {
            let checked = dme(env, &rewritten);
            if checked.b == B::Ask && wi(&checked.reason, &|r| matches!(r, Reason::Safety { breaker: Some(b), .. } if b == "dangerousRemoval")).is_some() {
                return Some(checked);
            }
        }
    }
    if env_flag("CLAUDE_CODE_DISABLE_INLINE_SHELL_RM_PROMPT") || !unreadable_inline_removal(&root) {
        return None;
    }
    let mut prompt = Perm::new(B::Ask, "This command passes a shell -c script that runs rm, and Claude Code could not check the script for dangerous removals. Approve only if you have read the script.");
    prompt.reason = Some(Reason::Safety {
        reason: "This shell -c script runs rm and could not be checked".into(),
        approvable: false,
        breaker: Some("dangerousRemoval".into()),
        also: vec![],
        removal_rule: Some("inline_shell_unchecked"),
    });
    prompt.suggestions = Some(vec![]);
    Some(prompt)
}

fn static_cwd_copy(root: &N, command: &str, cwd: &str) -> Option<String> {
    lre!(re_cwd, r"^[\p{L}\p{M}\p{N}_@%+=:,./~ ()&'-]+$", "");
    lre!(re_cwd_in_assign, r"^[A-Za-z_]\w*\+?=", "");
    if !re_cwd().is_match(cwd) {
        return None;
    }
    let mut pending = vec![(root, false)];
    let mut spans = Vec::new();
    while let Some((node, quoted)) = pending.pop() {
        match node.ty.as_str() {
            "ERROR" | "function_definition" | "declaration_command" | "unset_command" => return None,
            "variable_assignment" if node.text.starts_with("PWD=") || node.text.starts_with("PWD+=") => return None,
            "command" => {
                let words = readonly::xd(&node.text);
                let words = rules::command_words(&words, false);
                let name = words.first().and_then(|word| super::paths::command_name(word));
                if matches!(name.as_deref(), Some("cd" | "chdir" | "pushd" | "popd" | "eval" | "source" | "." | "alias" | "read"))
                    || words.iter().any(|word| word == "PWD" || word.starts_with("PWD="))
                {
                    return None;
                }
            }
            _ => {}
        }
        let cwd_word = match node.ty.as_str() {
            "simple_expansion" | "expansion" => matches!(node.text.as_str(), "$PWD" | "${PWD}"),
            "command_substitution" => node.children.len() == 3 && node.children[1].text == "pwd",
            _ => false,
        };
        if cwd_word {
            spans.push((node.start, node.end, quoted));
        } else if !matches!(node.ty.as_str(), "variable_assignment" | "expansion")
            && !(matches!(node.ty.as_str(), "word" | "concatenation" | "string") && re_cwd_in_assign().is_match(&node.text))
        {
            pending.extend(node.children.iter().rev().map(|child| (child, quoted || node.ty == "string")));
        }
    }
    let &(first, _, _) = spans.first()?;
    let mut rewritten = String::with_capacity(command.len());
    rewritten.push_str(&command[..first]);
    let mut end = first;
    for (start, stop, quoted) in spans {
        rewritten.push_str(command.get(end..start)?);
        if !quoted {
            rewritten.push('"');
        }
        rewritten.push_str(cwd);
        if !quoted {
            rewritten.push('"');
        }
        end = stop;
    }
    rewritten.push_str(command.get(end..)?);
    Some(rewritten)
}

fn shell_command(word: &str) -> bool {
    matches!(word.rsplit('/').next(), Some("sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "ash" | "hush" | "rbash"))
}

fn unreadable_inline_removal(root: &N) -> bool {
    lre!(re_script, r#"^['"]\s*(?:[^\s'";|&]*/)?rm(?:dir)?(?:[\s'"]|$)"#, "");
    lre!(re_shell_flag, r"^-[a-zA-Z]*c[a-zA-Z]*$", "");
    let invokes_removal = |words: &[N]| {
        words.windows(3).any(|w| shell_command(&w[0].text) && re_shell_flag().is_match(&w[1].text) && re_script().is_match(&w[2].text))
    };
    fn command_name(node: &N) -> Option<&str> {
        node.children.iter().find(|word| word.ty == "command_name").map(|word| word.text.as_str())
    }
    let xargs = |node: &N| command_name(node).is_some_and(|name| name.rsplit('/').next() == Some("xargs"));
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if node.ty == "command" && (xargs(node) || command_name(node).is_some_and(shell_command)) && invokes_removal(&node.children) {
            return true;
        }
        if node.ty == "redirected_statement" {
            let last = node.children.first().and_then(|head| if head.ty == "pipeline" { head.children.last() } else { Some(head) });
            // The parser can put words after a redirection target in the redirect node.
            if last.is_some_and(xargs) && node.children.iter().skip(1).any(|child| child.ty == "file_redirect" && invokes_removal(&child.children)) {
                return true;
            }
        }
        pending.extend(&node.children);
    }
    false
}

fn env_flag(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn declaration_readings(n: usize, keeps: Option<&[bool]>) -> Vec<Vec<bool>> {
    if n <= 3 {
        return (0..1usize << n).map(|s| (0..n).map(|o| (s >> o) & 1 == 1).collect()).collect();
    }
    let mut r: Vec<Vec<bool>> = vec![vec![false; n], vec![true; n]];
    if n <= 8 {
        for i in 0..n {
            r.push((0..n).map(|s| s == i).collect());
        }
    }
    if let Some(t) = keeps.filter(|t| t.len() == n) {
        if !r.iter().any(|i| i.as_slice() == t) {
            r.push(t.to_vec());
        }
    }
    r
}

fn expands_in_builtin(e: &Cmd) -> bool {
    let o = readonly::gz(&e.argv);
    let first = o.first().map(String::as_str).unwrap_or("");
    let tilde = |o: &[String]| o.iter().any(|a| readonly::tilde_user(a));
    if matches!(first, "test" | "[" | "[[") {
        return tilde(&o)
            || (!readonly::is_double_bracket(e)
                && (analyze::may_glob(e)
                    || (e.argv_unquoted_glob.is_none() && analyze::has_unquoted_glob(&e.text.replacen('[', "_", 1)))
                    || o.iter().any(|a| readonly::placeholder_operand(a) && !a.contains('/'))));
    }
    let reads = |s: &str| analyze::fn_builtin(s) || matches!(s, "printf" | "read" | "wait" | "jobs" | "compgen" | "fc");
    if o.iter().any(|a| readonly::placeholder_operand(a)) && reads(first) {
        return true;
    }
    let g = o.get(1).map(String::as_str).unwrap_or("");
    if !reads(first) || !(analyze::may_glob(e) || tilde(&o)) {
        return false;
    }
    if first != "printf" {
        return !(first == "set" && g == "--");
    }
    let h = if g == "--" { 2 } else { 1 };
    let y = o.get(h).map(String::as_str).unwrap_or("");
    let r = e.argv.len().saturating_sub(o.len());
    (h == 1 && y.starts_with('-'))
        || e.carve_out_may_desync_quote_scan
        || e.argv_unquoted_glob.as_ref().map(Vec::len) != Some(e.argv.len())
        || e.argv_unquoted_glob.as_ref().and_then(|v| v.get(r + h)) != Some(&false)
        || readonly::tilde_user(y)
        || !readonly::printf_format_plain(y)
}

fn assigned_values(command: &str, mut r: Perm) -> Perm {
    if r.b == B::Deny {
        return r;
    }
    let z = r.b == B::Allow && !env_flag("CLAUDE_CODE_DISABLE_EXPORTED_VARIABLE_PROMPT");
    lre!(re_expanding, r"[$`|*?[~<]", "");
    if !(z || re_expanding().is_match(command)) {
        return r;
    }
    if matches!(&r.reason, Some(Reason::Other { reason, miss: None }) if *reason == format!("Bash({})", rules::js_trim(command))) {
        return r;
    }
    let root = root_of(command);
    let mut prefixes: Vec<Option<Vec<bool>>> = vec![None];
    if let Outcome::Simple(s) = analyze::analyze(command) {
        if let Some(n) = s.declaration_prefixes {
            prefixes.extend(declaration_readings(n, s.declaration_prefix_bash_keeps.as_deref()).into_iter().map(Some));
        }
    }
    let readings: Vec<Outcome> = prefixes.into_iter().map(|declaration_prefix| analyze::analyze_with(command, &Opts { declaration_prefix, ..Default::default() })).collect();
    let piped = root.as_ref().is_some_and(|t| compound_of(t, command).pipe_segments.len() > 1);
    let pe = readings.iter().any(|v| matches!(v, Outcome::Simple(s) if s.commands.iter().any(expands_in_builtin)));
    let ze = readings.iter().any(|v| {
        let Outcome::Simple(s) = v else { return false };
        if s.uses_assigned_value || (piped && super::perm_kvn::unsafe_bare(&s.bare_assignment_names)) {
            return true;
        }
        if !z {
            return false;
        }
        let mut qe = s.bare_assignment_names.clone();
        for c in &s.commands {
            if c.argv.first().map(String::as_str) != Some("export") {
                continue;
            }
            for tt in &c.argv {
                if let Some(at) = qe.iter().position(|st| tt.starts_with(&format!("{st}="))) {
                    qe.remove(at);
                }
            }
        }
        super::perm_kvn::unsafe_bare(&qe)
    });
    if r.b != B::Allow {
        if pe || ze {
            r.suggestions = Some(vec![]);
        }
        return r;
    }
    if pe || ze || readings.iter().any(|v| !matches!(v, Outcome::Simple(_))) {
        let reason = if pe {
            "A wildcard, a ~ name or a value filled in when the command runs could change what this command does, so it can't be checked before it runs"
        } else if ze {
            "A variable set in this command can't be checked before it runs"
        } else {
            "This command couldn't be checked automatically"
        };
        let mut p = Perm::ask_reason(reason, "assigned-variable");
        p.b = B::Pass;
        p.suggestions = Some(vec![]);
        return p;
    }
    r
}

fn background_operator(e: &N) -> bool {
    for o in &e.children {
        if o.ty == "ERROR" {
            return true;
        }
        if o.ty == "&" {
            if e.ty != "binary_expression" {
                return true;
            }
            continue;
        }
        if background_operator(o) {
            return true;
        }
    }
    false
}

pub(super) fn cd_command(text: &str) -> bool {
    readonly::is_cd(text.trim())
}

fn git_command(text: &str) -> bool {
    readonly::is_git(text.trim())
}

fn ask_other(reason: &str, miss: &'static str) -> Perm {
    Perm::ask_reason(reason.to_string(), miss)
}

fn root_of(command: &str) -> Option<N> {
    match analyze::parse_command(command) {
        analyze::Parsed::Tree(t) => Some(t),
        analyze::Parsed::Abort => None,
    }
}

fn fan(e: Perm, o: &Perm, s: bool) -> Perm {
    let non_approvable = |p: &Perm| wi(&p.reason, &|r| matches!(r, Reason::Safety { approvable: false, .. }) && !rw(r)).is_some();
    let (g, h) = (non_approvable(&e), non_approvable(o));
    if (e.b == B::Deny || (s && e.b == B::Ask && !e.overridable)) && (aw(&e) > aw(o) || (aw(&e) == aw(o) && g && !h)) {
        e
    } else {
        o.clone()
    }
}

struct Compound {
    has_subshell: bool,
    has_command_group: bool,
    pipe_segments: Vec<String>,
    has_assignment_stage: bool,
}

fn compound_of(root: &N, command: &str) -> Compound {
    const STMT: &[&str] = &["if_statement", "while_statement", "for_statement", "c_style_for_statement", "case_statement", "function_definition", "do_group", "elif_clause", "else_clause"];
    struct St {
        sub: bool,
        group: bool,
    }
    fn walk(children: &[N], st: &mut St) {
        for te in children {
            if te.ty == "list" {
                for e in &te.children {
                    match e.ty.as_str() {
                        "&&" | "||" => {}
                        t if t == "list" || t == "redirected_statement" || t == "pipeline" || t == "negated_command" || STMT.contains(&t) => walk(std::slice::from_ref(e), st),
                        "subshell" => st.sub = true,
                        "compound_statement" => st.group = true,
                        _ => {}
                    }
                }
            } else if te.ty == ";" {
            } else if te.ty == "pipeline" {
                walk(&te.children, st);
            } else if te.ty == "subshell" {
                st.sub = true;
            } else if te.ty == "compound_statement" {
                st.group = true;
            } else if matches!(te.ty.as_str(), "command" | "declaration_command" | "variable_assignment") {
            } else if te.ty == "redirected_statement" {
                for le in &te.children {
                    if le.ty != "file_redirect" {
                        walk(std::slice::from_ref(le), st);
                    }
                }
            } else if te.ty == "negated_command" || STMT.contains(&te.ty.as_str()) || !te.children.is_empty() {
                walk(&te.children, st);
            }
        }
    }
    let mut st = St { sub: false, group: false };
    walk(&root.children, &mut st);
    let mut pipes: Vec<(usize, usize)> = Vec::new();
    fn visit(n: &N, pipes: &mut Vec<(usize, usize)>) {
        if n.ty == "pipeline" {
            for c in &n.children {
                if c.ty == "|" || c.ty == "|&" {
                    pipes.push((c.start, c.end));
                }
            }
        }
        for c in &n.children {
            visit(c, pipes);
        }
    }
    visit(root, &mut pipes);
    pipes.sort();
    let bytes = command.as_bytes();
    let mut segs: Vec<String> = Vec::new();
    if pipes.is_empty() {
        segs.push(command.to_string());
    } else {
        let mut o = 0;
        for (g, h) in &pipes {
            let y = String::from_utf8_lossy(&bytes[o.min(bytes.len())..(*g).min(bytes.len())]).trim().to_string();
            if !y.is_empty() {
                segs.push(y);
            }
            o = *h;
        }
        let s = String::from_utf8_lossy(&bytes[o.min(bytes.len())..]).trim().to_string();
        if !s.is_empty() {
            segs.push(s);
        }
    }
    fn fvn(n: &N) -> bool {
        n.children.iter().any(|o| (n.ty == "pipeline" && o.ty.starts_with("variable_assignment")) || fvn(o))
    }
    Compound { has_subshell: st.sub, has_command_group: st.group, pipe_segments: segs, has_assignment_stage: fvn(root) }
}

fn without_output_redirections(segment: &str) -> String {
    if !segment.contains('>') {
        return segment.to_string();
    }
    let Some(root) = root_of(segment) else { return segment.to_string() };
    let mut reds: Vec<(usize, usize)> = Vec::new();
    fn visit(n: &N, out: &mut Vec<(usize, usize)>) {
        if n.ty == "file_redirect" {
            let g = &n.children;
            if let Some(h) = g.iter().position(|a| a.ty == ">" || a.ty == ">>") {
                if let Some(r) = g.get(h + 1) {
                    out.push((n.start, r.end));
                }
            }
        }
        for c in &n.children {
            visit(c, out);
        }
    }
    visit(&root, &mut reds);
    if reds.is_empty() {
        return segment.to_string();
    }
    reds.sort();
    let b = segment.as_bytes();
    let mut out = String::new();
    let mut h = 0usize;
    for (s, e) in reds {
        if s >= h {
            out.push_str(&String::from_utf8_lossy(&b[h..s]));
            h = e;
        }
    }
    out.push_str(&String::from_utf8_lossy(&b[h.min(b.len())..]));
    lre!(re_sp, r"[ \t]+", "");
    lre!(re_nl, r" ?\n ?", "");
    re_nl().replace_all(&re_sp().replace_all(&out, " "), "\n").trim().to_string()
}

pub(super) fn x0e(env: &Env, command: &str, a: Option<Reading>, depth: usize) -> Perm {
    let root = root_of(command);
    let opts = Opts { reads_divergent_shapes: a == Some(Reading::Read), declaration_prefix: super::inline_shell::declaration_prefix(), ..Default::default() };
    let le = analyze::analyze_with(command, &opts);
    let se = match &le {
        Outcome::Simple(s) => Some(analyze::check_argv(&s.commands, true, Some(s.has_loop))),
        Outcome::Complex(_) => None,
    };
    if a.is_none() {
        let diverges = match (&le, &se) {
            (Outcome::Complex(tc), _) => tc.divergent_shape,
            (_, Some(se)) => !se.ok,
            _ => false,
        };
        if diverges {
            let wr = x0e(env, command, Some(Reading::Read), depth);
            let jr = x0e(env, command, Some(Reading::Refused), depth);
            let ss = aw(&wr) as i32 - aw(&jr) as i32;
            return if ss > 0 || (ss == 0 && ume(&wr) > ume(&jr)) { wr } else { jr };
        }
    }
    let home = env.home.clone();
    match &le {
        Outcome::Complex(tc) => {
            if let Some(hit) = rm::yyt(command, false, command, &home, None) {
                return f0e(&hit, false);
            }
            if let Some(r) = &root {
                if let Some(h) = hxn(env, r, command, a) {
                    return h;
                }
            }
            if let Some(p) = ame(&root, command, depth != 0) {
                return p;
            }
            let mut p = Perm::ask_reason(tc.reason.clone(), "too-complex");
            p.suggestions = Some(vec![]);
            p
        }
        Outcome::Simple(simple) => {
            let se = se.unwrap();
            if !se.ok && a != Some(Reading::Read) {
                if let Some(hit) = rm::yyt(command, true, command, &home, None) {
                    return f0e(&hit, false);
                }
                if let Some(p) = super::inline_shell::z0e(env, command, command, a, &[], &simple.commands) {
                    return p;
                }
                let mut p = ask_other(&se.reason, "semantics");
                p.suggestions = Some(vec![]);
                return p;
            }
            normal(env, command, a, depth, root.as_ref(), simple)
        }
    }
}

fn normal(env: &Env, command: &str, a: Option<Reading>, depth: usize, root: Option<&N>, simple: &analyze::Simple) -> Perm {
    let ve: &Vec<Cmd> = &simple.commands;
    let all_redirects: Vec<Redirect> = ve.iter().flat_map(|c| c.redirects.clone()).collect();
    let bt: Perm = match root {
        None => Perm::pass("Failed to parse command"),
        Some(r) => {
            let comp = compound_of(r, command);
            if comp.has_subshell || comp.has_command_group {
                ask_other(SHELL_OPERATORS, "shell-operators")
            } else if comp.pipe_segments.len() <= 1 {
                Perm::pass("No pipes found in command")
            } else {
                pipes(env, command, a, depth, &comp, ve)
            }
        }
    };
    if bt.b != B::Pass {
        let shell_ops = bt.b == B::Ask && matches!(&bt.reason, Some(Reason::Other { miss: Some("shell-operators"), .. }));
        if shell_ops {
            if let Some(r) = root {
                if let Some(bi) = hxn(env, r, command, a) {
                    return bi;
                }
            }
        }
        let jr = readonly_cd(command);
        let ir = jr || ve.iter().any(|c| cd_command(&c.text));
        let hn: Vec<&Cmd> = if jr { not_after_cd(ve, simple.has_loop) } else { ve.iter().collect() };
        let in_hn = |c: &Cmd| hn.iter().any(|h| std::ptr::eq(*h, c));
        let ss = eme(env, ve, &all_redirects, &env.cwd, ir, &in_hn);
        let fs = !shell_ops || a == Some(Reading::Read);
        let ms = fan(ss, &bt, fs);
        if !ir || jr || ms.b == B::Deny {
            return ms;
        }
        let gs0 = eme(env, ve, &all_redirects, &env.cwd, false, &|_| true);
        let gs = fan(gs0, &bt, fs);
        if gs != ms && gs.b == B::Ask && ms.b == B::Ask && !jt(&gs) && !jt(&ms) {
            let on_wire = [&ms, &gs].iter().any(|p| matches!(&p.reason, Some(Reason::Safety { .. })));
            let mut out = gs.clone();
            out.message = format!("{}\n\n{}", ms.message, gs.message);
            out.suggestions = Some(vec![]);
            out.reason = Some(Reason::Sub { reasons: unique_labels(vec![(command.to_string(), ms.clone()), (command.to_string(), gs.clone())]), on_wire_safety: on_wire });
            return out;
        }
        return if aw(&gs) > aw(&ms) { gs } else { ms };
    }
    sub_flow(env, command, a, simple)
}

fn readonly_cd(command: &str) -> bool {
    readonly::le(command).iter().any(|s| cd_command(s.trim()))
}

fn not_after_cd(ve: &[Cmd], has_loop: bool) -> Vec<&Cmd> {
    let idx = ve.iter().position(|g| cd_command(&g.text) || matches!(readonly::gz(&g.argv).first().map(String::as_str), Some("eval" | "source" | ".")));
    match idx {
        Some(s) if !has_loop => ve[..s].iter().collect(),
        _ => vec![],
    }
}

fn pipes(env: &Env, command: &str, a: Option<Reading>, depth: usize, comp: &Compound, ve: &[Cmd]) -> Perm {
    let raw = &comp.pipe_segments;
    let stripped: Vec<String> = raw.iter().map(|s| without_output_redirections(s)).collect();
    let mut u: Vec<(String, Perm)> = Vec::new();
    let mut zl: Vec<(String, Perm)> = Vec::new();
    for (i, seg) in stripped.iter().enumerate() {
        let qe = seg.trim().to_string();
        if qe.is_empty() {
            let st = raw[i].trim().to_string();
            let kt = x0e(env, &st, a, depth + 1);
            let bt = if kt.b == B::Pass { Perm::allow_reason("Bare output redirection with no command; path layer approved") } else { kt };
            set(&mut u, &st, bt.clone());
            zl.push((st, bt));
            continue;
        }
        let je = x0e(env, &qe, a, depth + 1);
        set(&mut u, &qe, je.clone());
        let tt = raw[i].trim().to_string();
        zl.push((tt, je));
    }
    if let Some((k, v)) = u.iter().find(|(_, v)| v.b == B::Deny) {
        let mut p = Perm::new(B::Deny, if v.b == B::Deny { v.message.clone() } else { format!("Permission denied for: {k}") });
        p.reason = Some(Reason::Sub { reasons: u.clone(), on_wire_safety: false });
        return p;
    }
    let e_fn = || -> Option<Perm> { g4(u.iter().map(|(_, v)| v), true).or_else(|| g4(u.iter().map(|(_, v)| v), false)).cloned() };
    let cds = stripped.iter().filter(|s| cd_command(s.trim())).count();
    if cds > 1 {
        if let Some(v) = e_fn() {
            return v;
        }
        return ask_other(MULTI_CD, "multi-cd");
    }
    let se = u.iter().all(|(_, v)| v.b == B::Allow);
    {
        let (mut has_cd, mut has_git) = (false, false);
        for c in ve {
            if cd_command(&c.text) {
                has_cd = true;
            }
            if git_command(&c.text) {
                has_git = true;
            }
        }
        if has_git && (git_structure_writes(ve, &env.cwd, env) || ome(command)) {
            if let Some(t) = e_fn() {
                return t;
            }
            return ask_other(GIT_INIT, "cd-git-compound");
        }
        if has_cd && has_git && !cd_is_noop(ve, env) {
            if let Some(st) = e_fn() {
                return st;
            }
            return ask_other(CD_GIT, "cd-git-compound");
        }
    }
    if se {
        let mut p = Perm::new(B::Allow, "");
        p.reason = Some(Reason::Sub { reasons: unique_labels(zl), on_wire_safety: false });
        return pipe_assignment_check(p, &stripped, ve, comp);
    }
    let mut pe: Vec<Value> = Vec::new();
    for (_, v) in &u {
        if v.b != B::Allow {
            if let Some(s) = &v.suggestions {
                pe.extend(s.iter().cloned());
            }
        }
    }
    let mut p = Perm::new(B::Ask, sub_message(&u));
    p.reason = Some(Reason::Sub { reasons: u.clone(), on_wire_safety: false });
    p.suggestions = if pe.is_empty() { None } else { Some(pe) };
    p
}

fn set(u: &mut Vec<(String, Perm)>, k: &str, v: Perm) {
    if let Some(e) = u.iter_mut().find(|(a, _)| a == k) {
        e.1 = v;
    } else {
        u.push((k.to_string(), v));
    }
}

fn pipe_assignment_check(allowed: Perm, segments: &[String], ve: &[Cmd], comp: &Compound) -> Perm {
    let refuse = || {
        let mut p = ask_other("The parts of this pipe can't be checked one by one, so the command needs approval", "assigned-variable");
        p.suggestions = Some(vec![]);
        p
    };
    if !comp.has_assignment_stage {
        let shape = |cmds: &[Cmd]| -> Vec<(Vec<(String, String)>, Vec<String>)> {
            cmds.iter().filter(|c| c.env_vars.len() + c.argv.len() > 0).map(|c| (c.env_vars.iter().map(|e| (e.name.clone(), e.value.clone())).collect(), c.argv.clone())).collect()
        };
        let mut flat: Vec<Cmd> = Vec::new();
        for s in segments {
            let opts = Opts { reads_divergent_shapes: true, ..Default::default() };
            match analyze::analyze_with(s, &opts) {
                Outcome::Simple(sm) => flat.extend(sm.commands),
                _ => return allowed,
            }
        }
        if shape(&flat) == shape(ve) {
            return allowed;
        }
    }
    refuse()
}

pub fn sub_message(reasons: &[(String, Perm)]) -> String {
    let parts: Vec<String> = reasons.iter().filter(|(_, o)| matches!(o.b, B::Ask | B::Pass)).map(|(t, _)| strip_output_redirections(t)).collect();
    if parts.is_empty() {
        return "This Bash command contains multiple operations that require approval".to_string();
    }
    let n = parts.len();
    format!("This Bash command contains multiple operations. The following part{} {} approval: {}", if n == 1 { "" } else { "s" }, if n == 1 { "requires" } else { "require" }, parts.join(", "))
}

fn strip_output_redirections(t: &str) -> String {
    let s = without_output_redirections(t);
    if s != t && !s.is_empty() { s } else { t.to_string() }
}

fn ome(command: &str) -> bool {
    let rn = |e: &str| -> bool {
        let o = normalize(&e.replace("//", "/"));
        let o = o.trim_start_matches("./").trim_start_matches('/').to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s");
        o == "head" || o.starts_with("objects/") || o == "objects" || o.starts_with("refs/") || o == "refs" || o.starts_with("hooks/") || o == "hooks"
    };
    for g in readonly::le(command) {
        let h = g.trim();
        let argv = readonly::gz(&readonly::xd(h));
        let Some(first) = argv.first() else { continue };
        let cleaned = first.replace(['\\', '\'', '"'], "");
        let Some(s) = super::paths::command_name(&cleaned) else { continue };
        let Some(kind) = super::paths::op_kind(&s) else { continue };
        if !(kind == "write" || kind == "create") || matches!(s.as_str(), "rm" | "rmdir" | "sed") {
            continue;
        }
        let y = super::paths::path_args(&s, &argv[1..], "~");
        let cp_mv = s == "cp" || s == "mv";
        let z = y.last().cloned();
        let zz = z.as_deref().is_some_and(|z| {
            lre!(re_up, r"^(?:\.\./)*\.\./?$", "");
            z == "." || z == "./" || z.is_empty() || re_up().is_match(z)
        });
        for te in &y {
            if rn(te) {
                return true;
            }
            if cp_mv && zz && Some(te) != z.as_ref() {
                let leaf = te.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                if rn(leaf) {
                    return true;
                }
            }
        }
    }
    redirect_targets(command).iter().any(|t| rn(t))
}

fn redirect_targets(command: &str) -> Vec<String> {
    match analyze::analyze(command) {
        Outcome::Simple(s) => s.commands.iter().flat_map(|c| c.redirects.iter()).filter(|r| matches!(r.op.as_str(), ">" | ">|" | "&>" | ">>" | "&>>" | ">&")).map(|r| r.target.clone()).collect(),
        _ => vec![],
    }
}

fn git_structure_writes(cmds: &[Cmd], cwd: &str, env: &Env) -> bool {
    let touches = |target: &str| -> bool { bj(target, cwd, env) };
    for s in cmds {
        for u in &s.redirects {
            if matches!(u.op.as_str(), "<" | "<<" | "<<<" | "<&") {
                continue;
            }
            if analyze::has_placeholder(&u.target) || touches(&u.target) {
                return true;
            }
        }
        let g = readonly::gz(&s.argv);
        let Some(first) = g.first() else { continue };
        if analyze::has_placeholder(first) {
            return true;
        }
        let Some(h) = super::paths::command_name(first) else { continue };
        let Some(y) = super::paths::op_kind(&h) else { continue };
        if !(y == "write" || y == "create") || matches!(h.as_str(), "rm" | "rmdir" | "sed") {
            continue;
        }
        let r = super::paths::path_args(&h, &g[1..], &env.home);
        let a = h == "mkdir" && g[1..].iter().any(|u| (u.starts_with('-') && !u.starts_with("--") && u.contains('p')) || (u.starts_with("--p") && "--parents".starts_with(u.as_str())));
        for u in &r {
            if analyze::has_placeholder(u) {
                return true;
            }
            let hit = if a {
                touches(u) || (1..u.len()).any(|i| u.is_char_boundary(i) && u.as_bytes()[i] == b'/' && u.as_bytes()[i - 1] != b'/' && touches(&u[..i]))
            } else {
                touches(u)
            };
            if hit {
                return true;
            }
        }
    }
    false
}

fn bj(e: &str, cwd: &str, env: &Env) -> bool {
    if e.is_empty() {
        return false;
    }
    let target = {
        let t = tilde(e, &env.home);
        if t.starts_with('~') {
            return true;
        }
        realpath(&resolve(cwd, &t)).0
    };
    let y = realpath(cwd).0;
    let rel = |from: &str, to: &str| -> String {
        let f: Vec<&str> = from.split('/').filter(|s| !s.is_empty()).collect();
        let t: Vec<&str> = to.split('/').filter(|s| !s.is_empty()).collect();
        let mut i = 0;
        while i < f.len() && i < t.len() && f[i] == t[i] {
            i += 1;
        }
        let mut parts: Vec<String> = vec!["..".to_string(); f.len() - i];
        parts.extend(t[i..].iter().map(|s| s.to_string()));
        parts.join("/")
    };
    let patt = |le: &str| -> bool {
        if le.is_empty() || le.starts_with("../") || le == ".." || le.starts_with('/') {
            return false;
        }
        let s = le.to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s");
        s == "head" || s.starts_with("objects/") || s == "objects" || s.starts_with("refs/") || s == "refs" || s.starts_with("hooks/") || s == "hooks"
    };
    if patt(&rel(&y, &target)) {
        return true;
    }
    let r = rel(&y, &target);
    if !(r == ".." || r.starts_with("../")) {
        return false;
    }
    let root = env.roots.first().cloned().unwrap_or_else(|| cwd.to_string());
    let z = realpath(&root).0;
    let zr = rel(&z, &target);
    if zr.is_empty() || zr == ".." || zr.starts_with("../") {
        return false;
    }
    let mut te = y.clone();
    loop {
        te = dirname(&te);
        if patt(&rel(&te, &target)) {
            return true;
        }
        if te == z || te == dirname(&te) {
            break;
        }
    }
    false
}

fn cd_is_noop(ve: &[Cmd], env: &Env) -> bool {
    let cds: Vec<&Cmd> = ve.iter().filter(|c| cd_command(&c.text)).collect();
    if cds.len() != 1 {
        return false;
    }
    let c = cds[0];
    if !c.env_vars.is_empty() || !c.redirects.is_empty() || c.argv.len() != 2 || c.argv[0] != "cd" || analyze::has_placeholder(&c.argv[1]) {
        return false;
    }
    let t = &c.argv[1];
    if t.starts_with('-') || !(t.starts_with('/') || t.starts_with("./") || t.starts_with("../") || t == "." || t == "..") {
        return false;
    }
    if t.contains(['$', '`', '*', '?', '[', '\\']) {
        return false;
    }
    realpath(&resolve(&env.cwd, t)).0 == realpath(&env.cwd).0
}

fn sub_flow(env: &Env, command: &str, a: Option<Reading>, simple: &analyze::Simple) -> Perm {
    let ve = &simple.commands;
    let all_redirects: Vec<Redirect> = ve.iter().flat_map(|c| c.redirects.clone()).collect();
    let lt = env.cwd.clone();
    let mut rn: Vec<String> = Vec::new();
    let mut xt: Vec<&Cmd> = Vec::new();
    {
        let real = realpath(&lt).0;
        let plain = |d: &str| !d.contains(|ch: char| ch.is_whitespace() || "\\$`'\"*?[]{}<>|&;()".contains(ch));
        for c in ve {
            let skip = ((c.text == format!("cd {lt}") && plain(&lt)) || (c.text == format!("cd {real}") && plain(&real)))
                && c.argv.len() == 2
                && c.argv[0] == "cd"
                && c.env_vars.is_empty()
                && c.redirects.is_empty()
                && !c.argv[1].contains(['*', '?', '[', ']'])
                && !analyze::has_placeholder(&c.argv[1]);
            if skip {
                continue;
            }
            rn.push(c.text.clone());
            xt.push(c);
        }
    }
    let en: Vec<&String> = rn.iter().filter(|w| cd_command(w)).collect();
    let owned: Vec<Cmd> = xt.iter().map(|c| (*c).clone()).collect();
    let hn_texts: Vec<String> = not_after_cd(&owned, simple.has_loop).into_iter().map(|c| c.text.clone()).collect();
    let in_hn = |c: &Cmd| hn_texts.iter().any(|h| *h == c.text);
    if en.len() > 1 {
        return multi_cd(env, command, a, ve, &lt, &in_hn);
    }
    let un = !en.is_empty();
    let mut ut = lt.clone();
    let mut n_flag = un;
    let mut cn = false;
    if un && rn.len() > 1 && rn.len() == ve.len() && cd_command(&rn[0]) && k0e(command) && command.trim_start().starts_with(&rn[0]) && {
        lre!(re_and, r"^[ \t]*&&", "");
        let t = command.trim_start();
        re_and().is_match(sub(t, rn[0].len(), t.len()))
    } {
        if let Some(wr) = fyt(xt[0], &lt, env) {
            ut = wr;
            n_flag = false;
            cn = true;
        }
    }
    let mut en_perm: Option<Perm> = None;
    if un && rn.iter().any(|w| git_command(w)) && !cd_is_noop(ve, env) {
        en_perm = Some(ask_other(CD_GIT, "cd-git-compound"));
    }
    let mut mn: Option<Perm> = None;
    let ut_env = env.with_cwd(&ut);
    if rn.iter().any(|w| git_command(w)) && (git_structure_writes(&owned, &ut, env) || ome(command)) {
        mn = Some(ask_other(GIT_INIT, "cd-git-compound"));
    }
    let mut gn: Vec<Perm> = Vec::new();
    for (i, r) in rn.iter().enumerate() {
        let e2 = if cn && i == 0 { env.with_cwd(&lt) } else { env.with_cwd(&ut) };
        gn.push(lyt(&e2, r, n_flag, xt.get(i).copied(), &simple.bare_assignment_names, &in_hn));
    }
    if gn.iter().any(|p| p.b == B::Deny) {
        let mut p = Perm::new(B::Deny, format!("Permission to use Bash with command {command} has been denied."));
        p.reason = Some(Reason::Sub { reasons: labelled(&rn, &xt, &gn), on_wire_safety: false });
        return p;
    }
    let fo: Vec<Cmd> = xt.iter().skip(if cn { 1 } else { 0 }).map(|c| (*c).clone()).collect();
    let uo = eme(&ut_env, &fo, &all_redirects, &ut, n_flag, &in_hn);
    if uo.b == B::Deny {
        return uo;
    }
    let co = super::inline_shell::z0e(env, command, command, a, &[], ve);
    let non_approvable = |p: &Perm| p.b == B::Ask && matches!(&p.reason, Some(Reason::Safety { approvable: false, .. }));
    let bo = if non_approvable(&uo) { uo.clone() } else { co.clone().unwrap_or_else(|| uo.clone()) };
    if non_approvable(&bo) {
        let routed = bo.reason.as_ref().is_some_and(|r| !p3(r) || rw(r));
        if routed {
            if let Some(wr) = g4(gn.iter(), true).or_else(|| g4(gn.iter(), false)).cloned().or(co) {
                return if matches!(&wr.reason, Some(Reason::Safety { breaker: Some(b), .. }) if b == "dangerousRemoval") { fx(wr, Some(&bo)) } else { wr };
            }
        }
        return bo;
    }
    if en_perm.is_some() || mn.is_some() {
        if let Some(wr) = g4(gn.iter(), true).or_else(|| g4(gn.iter(), false)) {
            return wr.clone();
        }
    }
    if let Some(e) = en_perm {
        return e;
    }
    if let Some(m) = mn {
        return m;
    }
    let ko = gn.iter().find(|p| p.b == B::Ask).cloned();
    let oo = gn.iter().filter(|p| p.b != B::Allow).count();
    if uo.b == B::Ask && ko.is_none() && !uo.overridable {
        return uo;
    }
    if let Some(k) = &ko {
        if oo == 1 {
            return k.clone();
        }
    }
    // `st = zlo(e)`: an exact rule for the whole command allows it when the rule lists the command as
    // written (or unwrapped), or the path layer passes in accept-edits mode.
    let wr = rules::js_trim(command);
    if let Some(rule) = rules::first_allow(&env.allow_rules, wr, rules::Mode::Exact) {
        let unwrapped = readonly::strip_wrappers(wr);
        let listed = [wr, unwrapped.as_str()].iter().any(|ir| rules::exact_rule(ir) && env.allow_rules.iter().any(|r| r == ir));
        let passes = || {
            let mut e2 = env.with_cwd(&ut);
            e2.mode = Mode::AcceptEdits;
            eme(&e2, &fo, &all_redirects, &ut, n_flag, &in_hn).b == B::Pass
        };
        if listed || passes() {
            let mut p = Perm::new(B::Allow, "");
            p.reason = Some(Reason::Other { reason: format!("Bash({rule})"), miss: None });
            return p;
        }
    }
    if gn.iter().all(|p| p.b == B::Allow) {
        let mut p = Perm::new(B::Allow, "");
        p.reason = Some(Reason::Sub { reasons: labelled(&rn, &xt, &gn), on_wire_safety: false });
        return p;
    }
    let mut zn: Vec<Perm> = Vec::new();
    for (i, r) in rn.iter().enumerate() {
        let e2 = if cn && i == 0 { env.with_cwd(&lt) } else { env.with_cwd(&ut) };
        let z = lyt(&e2, r, n_flag, xt.get(i).copied(), &simple.bare_assignment_names, &in_hn);
        zn.push(with_rule_suggestion(z, r));
    }
    if rn.len() == 1 {
        return zn.into_iter().next().unwrap();
    }
    let rank = |b: &B| match b {
        B::Deny => 3,
        B::Ask => 2,
        B::Pass => 1,
        B::Allow => 0,
    };
    let mut co: Vec<(String, Perm)> = Vec::new();
    for (i, jr) in rn.iter().enumerate() {
        let ir = &zn[i];
        match co.iter_mut().find(|(k, _)| k == jr) {
            None => co.push((jr.clone(), ir.clone())),
            Some((_, ss)) => {
                if rank(&ir.b) > rank(&ss.b) || (rank(&ir.b) == rank(&ss.b) && ir.reason.is_some() && ss.reason.is_none()) {
                    *ss = ir.clone();
                }
            }
        }
    }
    if zn.iter().all(|p| p.b == B::Allow) {
        let mut p = Perm::new(B::Allow, "");
        p.reason = Some(Reason::Sub { reasons: labelled(&rn, &xt, &zn), on_wire_safety: false });
        return p;
    }
    let mut or: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for (i, jr) in rn.iter().enumerate() {
        let ir = &zn[i];
        if ir.b == B::Ask || ir.b == B::Pass {
            let fs: Vec<Value> = qre(ir.suggestions.as_deref());
            for ms in fs.iter() {
                let k = ms.to_string();
                if !seen.contains(&k) {
                    seen.push(k);
                    or.push(ms.clone());
                }
            }
            if ir.b == B::Ask && fs.is_empty() {
                for ms in qre(Some(&suggest::rule_for_command(jr))) {
                    let k = ms.to_string();
                    if !seen.contains(&k) {
                        seen.push(k);
                        or.push(ms);
                    }
                }
            }
        }
    }
    or.truncate(5);
    let mut p = Perm::new(if ko.is_some() { B::Ask } else { B::Pass }, sub_message(&co));
    p.reason = Some(Reason::Sub { reasons: co, on_wire_safety: false });
    p.suggestions = if or.is_empty() { None } else { Some(vec![serde_json::json!({"type": "addRules", "rules": or, "behavior": "allow", "destination": "localSettings"})]) };
    p
}

fn qre(s: Option<&[Value]>) -> Vec<Value> {
    let mut out = Vec::new();
    for e in s.unwrap_or(&[]) {
        if e["type"] == "addRules" {
            if let Some(r) = e["rules"].as_array() {
                out.extend(r.iter().cloned());
            }
        }
    }
    out
}

fn with_rule_suggestion(z: Perm, text: &str) -> Perm {
    if matches!(z.b, B::Deny | B::Ask | B::Allow) {
        return z;
    }
    let mut p = z;
    p.suggestions = Some(suggest::rule_for_command(text));
    p
}

fn labelled(rn: &[String], xt: &[&Cmd], gn: &[Perm]) -> Vec<(String, Perm)> {
    let items: Vec<(String, Perm)> = gn
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let r = &rn[i];
            let dup = rn.iter().filter(|x| *x == r).count() > 1;
            let label = if dup {
                let mut parts = vec![r.clone()];
                if let Some(c) = xt.get(i) {
                    for u in &c.redirects {
                        let sp = if u.op == ">&" || u.op == "<&" { "" } else { " " };
                        parts.push(format!("{}{}{}{}", u.fd.map(|f| format!("{}", f as i64)).unwrap_or_default(), u.op, sp, u.target));
                    }
                }
                parts.join(" ")
            } else {
                r.clone()
            };
            (label, h.clone())
        })
        .collect();
    unique_labels(items)
}

pub(super) fn k0e(e: &str) -> bool {
    if e.contains("||") || e.contains(';') || e.contains('\n') {
        return false;
    }
    !e.replace("&&", "").contains('&')
}

pub(super) fn fyt(c: &Cmd, cwd: &str, env: &Env) -> Option<String> {
    if !c.env_vars.is_empty() || !c.redirects.is_empty() || c.argv.len() != 2 || c.argv[0] != "cd" {
        return None;
    }
    let g = &c.argv[1];
    if analyze::has_placeholder(g) || g.starts_with('-') {
        return None;
    }
    if !(g.starts_with('/') || g.starts_with("./") || g.starts_with("../") || g == "." || g == "..") {
        return None;
    }
    if !g.starts_with('/') && g.split('/').any(|s| s == "..") {
        return None;
    }
    if g.contains(['*', '?', '[', ']']) {
        return None;
    }
    let pc = fk(env, g, cwd, "read");
    if !pc.allowed || !in_working_dirs(env, std::slice::from_ref(&pc.resolved)) {
        return None;
    }
    Some(pc.resolved)
}

fn multi_cd(env: &Env, command: &str, a: Option<Reading>, ve: &[Cmd], lt: &str, in_hn: &dyn Fn(&Cmd) -> bool) -> Perm {
    let h4 = |p: &str| normalize(p);
    let roots: Vec<String> = {
        let mut v: Vec<String> = Vec::new();
        for r in std::iter::once(lt.to_string()).chain(env.roots.iter().cloned()) {
            let (real, _) = realpath(&r);
            for s in if real == r { vec![r.clone()] } else { vec![r.clone(), real] } {
                let n = h4(&s);
                if !v.contains(&n) {
                    v.push(n);
                }
            }
        }
        v
    };
    let ss = |t: &str| -> bool {
        let k = h4(t);
        roots.iter().any(|r| k == *r || k.starts_with(&format!("{}/", r.trim_end_matches('/'))))
    };
    let mut bi: Vec<String> = vec![h4(lt), h4(&realpath(lt).0)];
    bi.dedup();
    let mut ms = true;
    let mut stack: Vec<Vec<String>> = Vec::new();
    if let Some(is) = super::inline_shell::z0e(env, command, command, a, &[], ve) {
        return is;
    }
    for ts in ve {
        let g = readonly::gz(&ts.argv);
        let name = g.first().map(|s| s.rsplit(['/', '\\']).next().unwrap_or(s).to_string());
        let sr = name.as_deref().unwrap_or("");
        if matches!(sr, "cd" | "chdir" | "pushd" | "popd") {
            ms = ms && ts.argv[0] == sr && ts.env_vars.is_empty();
            if sr == "popd" {
                if g.len() == 1 && !stack.is_empty() {
                    bi = stack.pop().unwrap();
                } else {
                    ms = false;
                }
            } else {
                let rest: Vec<&String> = g[1..].iter().collect();
                let rest: Vec<&String> = if rest.first().is_some_and(|x| *x == "--") { rest[1..].to_vec() } else { rest };
                let ti = if rest.len() == 1 { Some(rest[0].clone()) } else { None };
                let mut li = false;
                let mut zi: Vec<String> = Vec::new();
                if let Some(ti) = ti.filter(|t| !t.starts_with(['-', '+']) && !t.starts_with('~') && !t.contains(['*', '?', '[']) && !analyze::has_placeholder(t) && !t.split(['/', '\\']).any(|s| s == "..")) {
                    li = true;
                    for qa in &bi {
                        let ta = if ti.starts_with('/') { h4(&ti) } else { h4(&resolve(qa, &ti)) };
                        let ip = realpath(&ta).0;
                        if !ss(&ta) || !ss(&ip) {
                            li = false;
                            break;
                        }
                        zi.push(h4(&ta));
                        zi.push(h4(&ip));
                    }
                }
                ms = ms && li;
                if li {
                    if sr == "pushd" {
                        stack.push(bi.clone());
                    }
                    let mut dedup: Vec<String> = Vec::new();
                    for z in zi {
                        if !dedup.contains(&z) {
                            dedup.push(z);
                        }
                    }
                    bi = dedup;
                }
            }
            continue;
        }
        if sr != "rm" && sr != "rmdir" {
            continue;
        }
        let us = rm::j_dollar(env, sr, &g[1..], !ms, !ms && !in_hn(ts));
        if us.b != B::Pass {
            return us;
        }
    }
    ask_other(MULTI_CD, "multi-cd")
}

fn hxn(env: &Env, root: &N, command: &str, a: Option<Reading>) -> Option<Perm> {
    let mut texts: Vec<String> = Vec::new();
    fn collect(n: &N, out: &mut Vec<String>) {
        let t = &n.text;
        if n.ty == "command_substitution" || n.ty == "process_substitution" {
            let xo = if t.starts_with("$(") || t.starts_with("<(") || t.starts_with(">(") { 2 } else if t.starts_with('`') { 1 } else { 0 };
            let fo = if t.ends_with(')') || t.ends_with('`') { t.len() - 1 } else { t.len() };
            out.push(sub(t, xo, fo).trim().to_string());
        }
        for c in &n.children {
            collect(c, out);
        }
    }
    collect(root, &mut texts);
    if texts.len() > 64 {
        if rm_word(command) {
            return Some(rm::av(
                "rm",
                format!("This command contains {} command substitutions \u{2014} too many to analyze for catastrophic removals. This requires explicit approval.", texts.len()),
                format!("not ruled out \u{2014} too many command substitutions to analyze ({})", texts.len()),
                "tooManySubstitutions",
            ));
        }
        return None;
    }
    let all: Vec<String> = std::iter::once(command.to_string()).chain(texts.clone()).collect();
    let qe = all.iter().any(|t| readonly::le(t).iter().any(|s| cd_command(s.trim())));
    let mut soft_slot: Option<Perm> = None;
    for cn in &all {
        for mn in readonly::le(cn) {
            let mut gn = mn.trim().to_string();
            if (gn.starts_with('{') && gn.trim_end().trim_end_matches(';').trim_end().ends_with('}')) || (gn.starts_with('(') && gn.ends_with(')')) {
                lre!(re_tail, r";?\s*[)}]$", "");
                gn = re_tail().replace_all(&gn[1..], "").trim().to_string();
            }
            if let Some(hit) = rm::yyt(&gn, false, command, &env.home, None) {
                return Some(f0e(&hit, true));
            }
            lre!(re_bt, r"`[^`]*`", "");
            lre!(re_sub, r"\$\([^()]*\)", "");
            lre!(re_param, r#"\$\{(?:[A-Za-z_][A-Za-z0-9_]*|[0-9]+|[@*#?!$-]):?[-=+?]"?((?:__CMDSUB__[/*.]*)+)"?\}"#, "");
            let mut fo = re_bt().replace_all(&gn, "__CMDSUB__");
            for _ in 0..16 {
                let next = re_sub().replace_all(&fo, "__CMDSUB__");
                if next == fo {
                    break;
                }
                fo = next;
            }
            for _ in 0..16 {
                let next = re_param().replace_all(&fo, "$1");
                if next == fo {
                    break;
                }
                fo = next;
            }
            let uo = fo != gn;
            let opts = Opts { reads_divergent_shapes: true, ..Default::default() };
            if let Outcome::Simple(s) = analyze::analyze_with(&fo, &opts) {
                lre!(re_tail_sub, r".(?:__CMDSUB__(?:(?!\.\.)[/*.])*)+(?:(?:/\.\.)+/*)?$", "");
                lre!(re_cut, r"(.)(?:__CMDSUB__(?:(?!\.\.)[/*.])*)+(?:((?:/\.\.)+)/*)?$", "");
                lre!(re_whole, r"^(?:__CMDSUB__[/*.]*)+$", "");
                lre!(re_rflag, r"^--r|^-[a-zA-Z]*[rR]", "");
                for yo in &s.commands {
                    let mut ko = yo.argv.clone();
                    if let Some(f) = ko.first_mut() {
                        *f = f.rsplit(['/', '\\']).next().unwrap_or(f).to_string();
                    }
                    let oo = readonly::gz(&ko);
                    let Some(name) = oo.first().and_then(|f| super::paths::command_name(f)) else { continue };
                    if name != "rm" && name != "rmdir" {
                        continue;
                    }
                    let zn: Vec<String> = oo[1..].to_vec();
                    let yn = rm::j_dollar(env, &name, &zn, qe, qe);
                    let soft = |p: &Perm| matches!(&p.reason, Some(Reason::Safety { reason, .. }) if reason.starts_with("Dangerous rm operation on mounted drive path: /") || reason.starts_with("Dangerous rmdir operation on mounted drive path: /"));
                    let mut co: Option<Perm> = if yn.b == B::Ask && soft(&yn) { Some(yn.clone()) } else { None };
                    if yn.b == B::Ask && co.is_none() {
                        return Some(yn);
                    }
                    if uo && zn.iter().any(|rr| re_tail_sub().is_match(rr)) {
                        let rr = zn.iter().position(|x| x == "--");
                        let qr = rr.unwrap_or(zn.len());
                        let mut wr = zn.clone();
                        for jr in [true, false] {
                            let ir: Vec<String> = zn
                                .iter()
                                .enumerate()
                                .map(|(gs, ms)| if jr && gs < qr && ms.starts_with('-') && !ms.contains('/') { ms.clone() } else { re_cut().replace_with(ms, |c| format!("{}{}", c.get(1).map(|m| m.as_str()).unwrap_or(""), c.get(2).map(|m| m.as_str()).unwrap_or(""))) })
                                .collect();
                            let ss = ir == wr;
                            wr = ir.clone();
                            if ss {
                                continue;
                            }
                            let mut fs = rm::j_dollar(env, &name, &ir, qe, qe);
                            if fs.b == B::Ask {
                                if let Some(Reason::Safety { removal_rule, .. }) = fs.reason.as_mut() {
                                    *removal_rule = Some("emptyExpansion");
                                }
                            }
                            if fs.b == B::Ask && !soft(&fs) {
                                return Some(fs);
                            }
                            if fs.b == B::Ask && co.is_none() {
                                co = Some(fs);
                            }
                        }
                    }
                    let nr: &[String] = match zn.iter().position(|x| x == "--") {
                        Some(i) => &zn[..i],
                        None => &zn,
                    };
                    if uo && name == "rm" && nr.iter().any(|rr| re_rflag().is_match(rr)) && zn.iter().any(|rr| re_whole().is_match(rr)) && !rm::env_flag("CLAUDE_CODE_DISABLE_SUBSTITUTION_RM_PROMPT") {
                        return Some(rm::av(
                            &name,
                            "Dangerous rm operation detected: the target is the output of a command substitution (`$(...)` or backticks) and cannot be checked before the command runs. This requires explicit approval and cannot be auto-allowed by permission rules.\n\nRun the substitution on its own first, then remove the literal paths it prints.".to_string(),
                            "on statically-unresolvable target: command substitution output".to_string(),
                            "wholeSubstitution",
                        ));
                    }
                    if soft_slot.is_none() {
                        soft_slot = co;
                    }
                }
            }
        }
    }
    // The `-c` scripts of the line and of its substitutions, read again; a substitution's scripts
    // follow the directory changes the line makes.
    let cds = if qe { super::inline_shell::cd_entries(&all) } else { vec![] };
    for cn in &all {
        let prefix: &[super::inline_shell::Entry] = if cn == command { &[] } else { &cds };
        if let Some(en) = super::inline_shell::z0e(env, command, cn, a, prefix, &[]) {
            return Some(match soft_slot {
                Some(z) if wi(&en.reason, &|r| matches!(r, Reason::Safety { breaker: Some(b), .. } if b == "dangerousRemoval")).is_none() => z,
                _ => en,
            });
        }
    }
    let mut hits: Vec<Perm> = Vec::new();
    let mut cmds: Vec<N> = Vec::new();
    fn commands(n: &N, out: &mut Vec<N>) {
        if n.ty == "command" {
            out.push(n.clone());
        }
        for c in &n.children {
            commands(c, out);
        }
    }
    commands(root, &mut cmds);
    let home_cmds: Vec<&N> = cmds.iter().filter(|c| c.text.contains("${HOME")).collect();
    let rm_cmds: Vec<&N> = cmds.iter().filter(|c| rm_like(&c.text)).collect();
    for c in home_cmds {
        hits.extend(dollar_0e(env, c, false, false, false));
    }
    let n_flag = !rm_cmds.is_empty() && (qe || cmds.iter().any(|c| cd_command(&c.text)));
    for c in rm_cmds {
        let found = dollar_0e(env, c, true, n_flag, true);
        hits.extend(found);
    }
    for cn in hits {
        let soft = matches!(&cn.reason, Some(Reason::Safety { reason, .. }) if reason.contains("mounted drive path: /"));
        if !soft {
            return Some(match soft_slot {
                Some(z) if wi(&cn.reason, &|r| matches!(r, Reason::Safety { breaker: Some(b), .. } if b == "dangerousRemoval")).is_none() => z,
                _ => cn,
            });
        }
        if soft_slot.is_none() {
            soft_slot = Some(cn);
        }
    }
    soft_slot
}

fn dollar_0e(env: &Env, e: &N, always: bool, absolute_only: bool, beside_unread: bool) -> Vec<Perm> {
    lre!(re_assign_redir, r"^(?:variable_assignment|\w+_redirect)$", "");
    lre!(re_subs, r"^(?:command|process)_substitution$", "");
    lre!(re_other, r"^(?:ansi_c_string|translated_string|brace_expression)$", "");
    lre!(re_word, r"^(?:word|concatenation)$", "");
    lre!(re_nosub, r"\$\(|`|[<>]\(", "");
    lre!(re_bs_ws, r"\\[ \t]", "");
    lre!(re_dq_dollar, r#"(?:^|[^"\\])\$""#, "");
    lre!(re_home, r"^\$\{HOME(?:\W[\s\S]*)?\}$", "");
    lre!(re_exp, r"expansion$", "");
    let swo = |t: &str| t.split_whitespace().any(|w| {
        let n = w.find('{');
        let r = w.rfind('}');
        let inner = match (n, r) {
            (Some(n), Some(r)) if r > n => &w[n + 1..r],
            _ => "",
        };
        inner.contains(',') || inner.contains("..")
    });
    let mut stack: Vec<N> = vec![e.clone()];
    let mut edits: Vec<(usize, usize, &'static str)> = Vec::new();
    let mut u = always;
    while let Some(n) = stack.pop() {
        if n.start < e.start || n.end > e.end {
            continue;
        }
        if n.ty == "file_redirect" || (e.ty == "command" && re_assign_redir().is_match(&n.ty)) {
            u = u || n.text.contains("${HOME");
            edits.push((n.start, n.end, ""));
        } else if re_subs().is_match(&n.ty) {
            edits.push((n.start, n.end, "__CMDSUB__"));
        } else if beside_unread && (re_other().is_match(&n.ty) || (re_word().is_match(&n.ty) && !re_nosub().is_match(&n.text) && (swo(&n.text) || re_bs_ws().is_match(&n.text) || re_dq_dollar().is_match(&n.text)))) {
            edits.push((n.start, n.end, "__OTHER_VAR__"));
        } else if (n.ty == "expansion" || n.ty == "ERROR") && re_home().is_match(&n.text) {
            u = true;
            edits.push((n.start, n.end, "$HOME\"\""));
        } else if re_exp().is_match(&n.ty) && n.text != "$HOME" && (e.ty == "command" || !e.text.contains(&format!("{}=", &n.text[1.min(n.text.len())..]))) {
            edits.push((n.start, n.end, "__OTHER_VAR__"));
        } else {
            stack.extend(n.children.iter().cloned());
        }
    }
    let base = e.text.as_bytes();
    edits.sort_by(|a, b| b.0.cmp(&a.0));
    let mut z: Vec<u8> = base.to_vec();
    let mut prev: Option<usize> = None;
    for (start, end, repl) in &edits {
        if prev == Some(*start) {
            continue;
        }
        prev = Some(*start);
        let (a, b) = (start.saturating_sub(e.start).min(z.len()), end.saturating_sub(e.start).min(z.len()));
        if a > b {
            continue;
        }
        z.splice(a..b, repl.bytes());
    }
    let z = String::from_utf8_lossy(&z).into_owned();
    if beside_unread && z.chars().count() > 10_000 {
        return vec![rm::av(
            "rm",
            "This command could not be fully checked for dangerous rm operations: not all of its nested commands or function substitutions could be analyzed. This requires explicit approval.".to_string(),
            "not ruled out \u{2014} some nested commands or function substitutions could not be analyzed".to_string(),
            "nestedSpansOverrun",
        )];
    }
    if !u {
        return vec![];
    }
    let opts = Opts { reads_divergent_shapes: true, ..Default::default() };
    let Outcome::Simple(s) = analyze::analyze_with(&z, &opts) else { return vec![] };
    lre!(re_cut, r"(.)(?:__CMDSUB__(?:(?!\.\.)[/*.])*)+(?:((?:/\.\.)+)/*)?$", "");
    let has_cmdsub = edits.iter().any(|x| x.2 == "__CMDSUB__");
    let mut out: Vec<Perm> = Vec::new();
    for c in &s.commands {
        let le = readonly::gz(&c.argv);
        let Some(name) = le.first().and_then(|f| super::paths::command_name(f)) else { continue };
        if name != "rm" && name != "rmdir" {
            continue;
        }
        let pe: Vec<String> = le[1..]
            .iter()
            .filter(|ve| ve.starts_with('-') || (!ve.contains("__OTHER_VAR__") && !(beside_unread && ve.contains("__CMDSUB__")) && (!absolute_only || ve.starts_with('~') || ve.starts_with('/'))))
            .cloned()
            .collect();
        let ze: Vec<String> = pe.iter().map(|ve| re_cut().replace_with(ve, |c| format!("{}{}", c.get(1).map(|m| m.as_str()).unwrap_or(""), c.get(2).map(|m| m.as_str()).unwrap_or("")))).collect();
        let variants: Vec<&Vec<String>> = if !beside_unread && has_cmdsub { vec![&pe, &ze] } else { vec![&pe] };
        for (i, ve) in variants.iter().enumerate() {
            let q = rm::j_dollar(env, &name, ve, false, false);
            if q.b == B::Ask {
                let mut q = q;
                if i == 1 {
                    if let Some(Reason::Safety { removal_rule, .. }) = q.reason.as_mut() {
                        *removal_rule = Some("emptyExpansion");
                    }
                }
                out.push(q);
            }
        }
    }
    out
}

fn rm_word(e: &str) -> bool {
    lre!(re_rm, r"\brm(?:dir)?\b", "");
    re_rm().is_match(e)
}

fn ame(root: &Option<N>, command: &str, nested: bool) -> Option<Perm> {
    let r = root.as_ref()?;
    if r.ty != "ERROR" && !dollar_si(r, true, &mut 32) {
        return None;
    }
    if rm_like(&r.text) || rm_like(command) || escape_codes(&r.text) || escape_codes(command) {
        return Some(rm::av(
            "rm",
            "This command could not be checked for dangerous rm operations: the shell may read it differently than it was parsed. This requires explicit approval.".to_string(),
            "not ruled out \u{2014} the shell may read this command differently than it was parsed".to_string(),
            "unparsed_line",
        ));
    }
    // A fragment cut out of a pipeline can look incomplete by itself.
    // Keep its approval requirement, but only infer an unspecified removal
    // from an ambiguous parse of the submitted command, not a fragment.
    if nested {
        return None;
    }
    let h = "Claude Code can't be sure it read this command the way the shell will, so it can't rule out a dangerous removal.";
    let mut p = Perm::new(B::Ask, format!("{h} This requires explicit approval. A command that deletes nothing can be sent again in plain syntax that bash and zsh both read, and that is not a workaround. A command that deletes anything, by rm or any other means, needs the user: do not send that part again."));
    p.reason = Some(Reason::Safety { reason: format!("{h} Read the command, and don't go ahead if you can't tell what it does."), approvable: false, breaker: Some("dangerousRemoval".into()), also: vec![], removal_rule: Some("unparsed_line") });
    p.suggestions = Some(vec![]);
    Some(p)
}

pub(super) fn escape_codes(e: &str) -> bool {
    lre!(re_a, r"\$'(?:\\'|[^'])*\\[xuUc0-7]", "");
    lre!(re_quote_escape, r#"'(?:\\'|"'")'"#, "");
    let un = e.replace("\\\n", "");
    [e.to_string(), un].iter().any(|o| re_a().is_match(o) || re_a().is_match(&re_quote_escape().replace_all(o, "'")))
}

pub(super) fn rm_like(e: &str) -> bool {
    lre!(re_rm, r"(?:^|[^\w.-]|\$\{[^{}:-]*:?-)rm(?:dir)?(?:\.exe)?(?![\w.-])", "i");
    lre!(re_q, r#"\$(?=['"])|['"\\]"#, "");
    lre!(re_default, r"\$\{[^{}:=?+-]*:?[-=?+]([^{}]*)\}", "");
    lre!(re_var1, r"\$[=~^]*(?:[A-Za-z_]\w*|[0-9]+|[@*#?!$-]|\{[^{}]*\})", "");
    lre!(re_var2, r"\$(?:[0-9]+|[@*#?!$-]|\{[^{}]*\})", "");
    let h = e.replace("\\\n", "");
    let y = |u: &str| re_q().replace_all(u, "");
    let g = |u: &str| re_default().replace_all(u, "$1");
    let r: Vec<String> = [h.clone(), y(&h), y(&h.replace("\\n", " ").replace("\\t", " ").replace("\\r", " "))].iter().flat_map(|u| vec![u.clone(), g(u)]).collect();
    if r.iter().any(|u| re_rm().is_match(u)) {
        return true;
    }
    for v in [re_var1(), re_var2()] {
        for z in [" ", ""] {
            if re_rm().is_match(&y(&v.replace_all(&g(&h), z))) {
                return true;
            }
            if r.iter().any(|zz| re_rm().is_match(&v.replace_all(zz, z))) {
                return true;
            }
        }
    }
    lre!(re_exe, r"\.exe$", "i");
    super::inline_shell::v0e(&h).iter().chain(super::inline_shell::v0e(&y(&h)).iter()).any(|u| super::inline_shell::byt(&re_exe().replace_all(u, "")))
}

fn dollar_si(e: &N, strict: bool, parses_left: &mut i64) -> bool {
    let variants: Vec<String> = if e.ty == "backtick_escape_unsupported" {
        lre!(re_esc, r#"\\([`$\\\n"])"#, "");
        let mut v: Vec<String> = Vec::new();
        for t in ["\\\"", "\""] {
            let s = re_esc().replace_with(&e.text, |c| {
                let n = c.get(1).unwrap().as_str();
                if n == "\n" {
                    String::new()
                } else if n == "\"" {
                    t.to_string()
                } else {
                    n.to_string()
                }
            });
            if !v.contains(&s) {
                v.push(s);
            }
        }
        v
    } else {
        vec![]
    };
    let take: Vec<&String> = if *parses_left > 0 { variants.iter().collect() } else { vec![] };
    *parses_left -= take.len() as i64;
    let parsed: Vec<N> = take.iter().filter_map(|o| root_of(o)).collect();
    lre!(re_bs, r"\\[`$\\]", "");
    if (strict && (parsed.len() < variants.len() || *parses_left < 0)) || (!take.is_empty() && !re_bs().is_match(&e.text) && parsed.iter().filter(|p| p.ty == "ERROR").count() == take.len()) {
        return true;
    }
    for c in e.children.iter().chain(parsed.iter()) {
        if dollar_si(c, strict, parses_left) {
            return true;
        }
    }
    false
}

fn session_only(list: &[Value]) -> bool {
    list.iter().all(|s| s["destination"] == "session")
}

fn would_allow(env: &Env, command: &str, list: &[Value]) -> bool {
    if root_of(command).is_some_and(|root| root.misreading == Some("words_after_test")) {
        return false;
    }
    let mut e2 = env.with_cwd(&env.cwd);
    for s in list {
        let Some(rules) = s["rules"].as_array() else { continue };
        for r in rules {
            let content = r["ruleContent"].as_str().unwrap_or("");
            match r["toolName"].as_str() {
                Some("Bash") => e2.allow_rules.push(content.to_string()),
                Some("Read") => {
                    if let Some(dir) = content.strip_prefix('/').and_then(|c| c.strip_suffix("/**")) {
                        e2.read_dirs.push(dir.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    check(&e2, command).b == B::Allow
}

fn requires_fresh_approval(perm: &Perm) -> bool {
    if perm.b != B::Ask {
        return false;
    }
    match &perm.reason {
        Some(Reason::Sub { reasons, .. }) => reasons.iter().any(|(_, part)| requires_fresh_approval(part)),
        _ => !perm.overridable,
    }
}

pub fn prompt_suggestions(env: &Env, command: &str, perm: &Perm) -> Option<Vec<Value>> {
    super::jsre::checked(|| prompt_suggestions_inner(env, command, perm)).unwrap_or_else(|_| Some(Vec::new()))
}

fn prompt_suggestions_inner(env: &Env, command: &str, perm: &Perm) -> Option<Vec<Value>> {
    let sugg = perm.suggestions.clone()?;
    let nested_safety = wi(&perm.reason, &|_| true).is_some() || matches!(&perm.reason, Some(Reason::Safety { .. }));
    let o: Vec<Value> = if !sugg.is_empty() && session_only(&sugg) && !nested_safety {
        let mut v = suggest::rule_for_command(command);
        v.extend(sugg);
        v
    } else {
        sugg
    };
    if o.is_empty() || o.iter().any(|m| m["type"] != "addRules") {
        return Some(o);
    }
    let all_read = o.iter().flat_map(|m| m["rules"].as_array().cloned().unwrap_or_default()).all(|r| r["toolName"] == "Read");
    if all_read {
        return Some(o);
    }
    // An exact rule for the whole compound must not mask a part that still
    // needs approval, even if the rule simulation accepts the compound.
    if matches!(&perm.reason, Some(Reason::Sub { .. })) && requires_fresh_approval(perm) {
        return if wi(&perm.reason, &|r| matches!(r, Reason::Safety { approvable: false, .. })).is_some() {
            Some(Vec::new())
        } else {
            None
        };
    }
    let u = command.trim();
    lre!(re_plain, r"^[^\r\n*]+$", "");
    let f: Vec<Value> = if re_plain().is_match(u) {
        vec![serde_json::json!({"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": u}], "behavior": "allow", "destination": "localSettings"})]
    } else {
        vec![]
    };
    if o == f {
        return Some(o);
    }
    if would_allow(env, command, &o) {
        return Some(o);
    }
    if !f.is_empty() && would_allow(env, command, &f) {
        return Some(f);
    }
    None
}
