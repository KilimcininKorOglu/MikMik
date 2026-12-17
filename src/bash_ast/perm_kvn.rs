use super::analyze::{Cmd, Redirect};
use super::paths;
use super::perm::*;
use super::readonly;
use super::rm;
use super::rules;
use super::suggest;
use serde_json::{json, Value};

fn uniq(v: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for x in v {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

pub fn i0(e: &str) -> Option<String> {
    paths::command_name(e)
}

struct Flag {
    name: String,
    value: Option<String>,
    after_operand: bool,
}

fn ecn(e: &[String]) -> Vec<Flag> {
    let mut o: Vec<Flag> = Vec::new();
    let mut s = false;
    let mut g = 0;
    while g < e.len() {
        let h = e[g].clone();
        if h == "--" {
            break;
        }
        if let Some(rest) = h.strip_prefix("--") {
            let y = rest.split('=').next().unwrap_or("").to_string();
            let r = h.find('=').map(|i| h[i + 1..].to_string());
            let a = if y.len() >= 2 && "suffix".starts_with(&y) {
                "S".to_string()
            } else if !y.is_empty() && "target-directory".starts_with(&y) {
                "t".to_string()
            } else if !y.is_empty() && "backup".starts_with(&y) {
                "b".to_string()
            } else {
                y
            };
            let value = match r {
                Some(v) => Some(v),
                None if a == "S" || a == "t" => {
                    g += 1;
                    e.get(g).cloned()
                }
                None => None,
            };
            o.push(Flag { name: a, value, after_operand: s });
        } else if h.starts_with('-') && h.len() > 1 {
            let chars: Vec<char> = h.chars().collect();
            let mut y = 1;
            while y < chars.len() {
                let r = chars[y];
                if r == 't' || r == 'S' {
                    let a: String = chars[y + 1..].iter().collect();
                    let value = if !a.is_empty() {
                        Some(a.clone())
                    } else {
                        g += 1;
                        e.get(g).cloned()
                    };
                    o.push(Flag { name: r.to_string(), value, after_operand: s });
                    if let Some(rest) = a.strip_prefix('=') {
                        o.push(Flag { name: r.to_string(), value: Some(rest.to_string()), after_operand: s });
                    }
                    break;
                }
                o.push(Flag { name: r.to_string(), value: None, after_operand: s });
                y += 1;
            }
        } else {
            s = true;
        }
        g += 1;
    }
    o
}

fn wgt(name: &str, o: &[String]) -> (bool, Vec<String>) {
    let mut s = false;
    let mut g: Vec<String> = Vec::new();
    if name == "cp" || name == "mv" {
        for h in o {
            if let Some(rest) = h.strip_prefix("--") {
                let y = rest.split('=').next().unwrap_or("");
                if !y.is_empty() && "target-directory".starts_with(y) {
                    s = true;
                    if let Some(i) = h.find('=') {
                        g.push(h[i + 1..].to_string());
                    }
                }
            } else if h.starts_with('-') && h.find('t').is_some_and(|i| i > 0) {
                s = true;
                let i = h.find('t').unwrap();
                if i < h.len() - 1 {
                    let y = h[i + 1..].to_string();
                    g.push(y.clone());
                    if let Some(r) = y.strip_prefix('=') {
                        g.push(r.to_string());
                    }
                }
            }
        }
    }
    (s, g)
}

fn ggt(args: &[String], te: &[String], ze: &[String]) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for f in ecn(args) {
        if f.name == "t" {
            v.push(f.value.unwrap_or_default());
        }
    }
    v.extend(ze.iter().cloned());
    for (i, g) in te.iter().enumerate() {
        if !g.starts_with('-') && te.get(i + 1).is_some_and(|n| n.starts_with('-')) {
            v.push(g.clone());
        }
    }
    if let Some(l) = te.last() {
        v.push(l.clone());
    }
    uniq(v).into_iter().filter(|x| !x.is_empty()).collect()
}

fn qgt(e: &[String], o: &[String]) -> Vec<String> {
    let mut s = Vec::new();
    for g in o {
        for h in e {
            let y = perm::basename(h);
            if h != g && y != "." && y != ".." {
                s.push(format!("{}/{y}", g.trim_end_matches(['/', '\\'])));
            }
        }
    }
    s
}

use super::perm as perm;

fn rcn(e: &[String], o: &[String]) -> bool {
    o.iter().any(|s| {
        let g = perm::basename(s);
        g == "." || g == ".." || (cfg!(target_os = "macos") && s.ends_with(['/', '\\']))
    }) || e.iter().any(|s| s.starts_with("--no-t") || (s.starts_with('-') && !s.starts_with("--") && s[1..].contains('T')))
}

fn vcn(e: &[String]) -> bool {
    e.iter().any(|o| o.starts_with("--pa") || o.starts_with("--b") || o.starts_with("--su") || (o.starts_with('-') && !o.starts_with("--") && o[1..].contains(['b', 'S'])))
}

fn ccn(e: &[String]) -> bool {
    let mut o = false;
    for s in e {
        if s == "--" {
            return !o;
        }
        if !s.starts_with('-') || s == "-" {
            o = true;
        } else if o || (if s.starts_with("--") { s.len() > 2 && matches!(s.as_bytes()[2], b'l' | b's') } else { s.contains(['l', 's']) }) {
            return false;
        }
    }
    true
}

fn hcn(name: &str, te: &[String]) -> Vec<String> {
    match name {
        "cp" | "mv" => {
            if te.len() >= 2 {
                te[..te.len() - 1].to_vec()
            } else {
                vec![]
            }
        }
        "sed" => te.to_vec(),
        _ => vec![],
    }
}

fn agt(name: &str, ast: Option<&Cmd>, args: &[String], operands: &[String]) -> Vec<String> {
    if name == "git" && ast.is_some_and(|a| !a.argv.iter().any(|x| x == "env")) {
        let sub = args.iter().find(|a| !a.starts_with('-'));
        if let Some(z) = sub {
            if !paths::unresolved(z) && z != "grep" && z != "diff" {
                return vec![];
            }
        }
    }
    let mut seen: Vec<String> = operands.to_vec();
    let mut h: Vec<String> = Vec::new();
    for a in args {
        if glob_index(a).is_some() && !seen.contains(a) {
            seen.push(a.clone());
            h.push(a.clone());
        }
    }
    if h.is_empty() {
        return h;
    }
    let Some(c) = ast else { return h };
    if c.carve_out_may_desync_quote_scan {
        return h;
    }
    let Some(y) = &c.argv_unquoted_glob else { return h };
    let r = c.argv.len() as i64 - args.len() as i64;
    if y.len() != c.argv.len() || r < 1 {
        return h;
    }
    let r = r as usize;
    h.into_iter().filter(|a| args.iter().enumerate().any(|(z, u)| u == a && y.get(r + z).copied().unwrap_or(false))).collect()
}

pub(crate) fn fenced_reads(name: &str, args: &[String], ast: Option<&Cmd>, home: &str) -> (Vec<String>, &'static str) {
    let z = paths::op_kind(name).unwrap_or("read");
    let u = paths::path_args(name, args, home);
    let zz = agt(name, ast, args, &u);
    let mut un = if z == "read" || wgt(name, args).0 { u } else { hcn(name, &u) };
    un.extend(zz);
    (un, z)
}

fn path_ask(msg: String, blocked: Option<String>, reason: Option<PR>, overridable: bool) -> Perm {
    let mut p = Perm::new(B::Ask, msg);
    p.blocked_path = blocked;
    p.reason = reason.as_ref().map(PR::to_reason);
    p.overridable = overridable;
    p
}

fn rule_deny(message: String, pc: &PC) -> Perm {
    let mut p = Perm::new(B::Deny, message);
    p.reason = pc.reason.as_ref().map(PR::to_reason);
    p
}

pub(crate) fn definition_read<'a>(path: &std::path::Path, mut roots: impl Iterator<Item = &'a std::path::Path>) -> bool {
    let definition = |dir: &std::path::Path| ["skills", "agents", "commands"].iter().any(|kind| path.starts_with(dir.join(kind)));
    if roots.any(|root| definition(&root.join(".claude"))) {
        return true;
    }
    !crate::config::restricted() && !crate::permissions::fence::Fence::current().reads
        && (definition(&crate::config::config_dir()) || crate::skills::cli_plugin_roots().iter().any(|root| path.starts_with(root)))
}

fn plain_cp_operand(word: &str) -> bool {
    let Some(first) = word.chars().next() else { return false };
    !word.chars().all(|c| c.is_ascii_digit())
        && (first.is_alphanumeric() || matches!(first, '_' | '.' | '/'))
        && !word[first.len_utf8()..].contains(['*', '?', '[', '#', '^', '='])
}

#[allow(clippy::too_many_arguments)]
pub fn kvn(env: &Env, name: &str, o: &[String], cwd: &str, h_cd: bool, op_override: Option<&str>, ast: Option<&Cmd>, operands: Option<Vec<String>>) -> Perm {
    let z = op_override.or_else(|| paths::op_kind(name)).unwrap_or("read");
    let u = operands.clone().unwrap_or_else(|| paths::path_args(name, o, &env.home));
    let zz = agt(name, ast, o, &u);
    let te: Vec<String> = if z == "read" { u.iter().chain(zz.iter()).cloned().collect() } else { u.clone() };
    if name == "tee" && te.is_empty() && zz.is_empty() {
        return Perm::pass("Path validation passed for tee command");
    }
    let se = match name {
        "cd" => !paths::cd_arity_ok(o),
        "cp" | "mv" => !paths::flags_free(o),
        _ => false,
    };
    let (pe, ze) = wgt(name, o);
    let ve = if name == "cp" || name == "mv" { ggt(o, &te, &ze) } else { vec![] };
    let qe = qgt(&te, &ve);
    let je: Vec<String> = if o.iter().any(|y| y.starts_with("--pa")) {
        let mut v = Vec::new();
        for y in &ve {
            for c in te.iter().filter(|c| *c != y) {
                v.push(format!("{}/{}", y.trim_end_matches(['/', '\\']), c.trim_start_matches(['/', '\\'])));
            }
        }
        v
    } else {
        vec![]
    };
    let tt = if name == "cp" || name == "mv" { ecn(o) } else { vec![] };
    let st: Vec<String> = tt.iter().filter(|y| y.name == "S").map(|y| y.value.clone().unwrap_or_default()).collect();
    let kt: Vec<String> = if vcn(o) { std::iter::once("~".to_string()).chain(st).filter(|x| !x.is_empty()).collect() } else { vec![] };
    let bt = |y: &str| !paths::unresolved(y) && (!h_cd || y.starts_with('/') || y.starts_with('~'));
    let lt: Vec<String> = if pe { te.clone() } else { hcn(name, &te) };
    let xt: Vec<String> = {
        let mut v: Vec<String> = Vec::new();
        v.extend(qe.iter().cloned());
        v.extend(je.iter().cloned());
        for y in ve.iter().chain(qe.iter()).chain(je.iter()) {
            for c in &kt {
                v.push(format!("{}{c}", y.trim_end_matches(['/', '\\'])));
            }
        }
        v
    };
    let hn: Vec<String> = if z == "read" { vec![] } else { lt.iter().chain(zz.iter()).cloned().collect() };
    let ut: Vec<PC> = hn.iter().map(|y| fk(env, y, cwd, "read")).collect();
    let leading = o.len().saturating_sub(te.len());
    let plain_cp = ast.is_some_and(|a| a.argv.first().map(String::as_str) == Some("cp") && a.argv_source_literal == Some(true) && a.env_vars.is_empty())
        && !h_cd
        && o[..leading].iter().all(|y| y == "--" || (y.len() > 1 && y.starts_with('-') && y[1..].chars().all(|c| matches!(c, 'p' | 'f' | 'i' | 'n' | 'v'))))
        && te.iter().all(|y| plain_cp_operand(y));
    let mut en_from_ut: Vec<bool> = Vec::with_capacity(te.len());
    let en: Vec<PC> = te
        .iter()
        .enumerate()
        .map(|(i, y)| {
            let source = if i < lt.len() { ut.get(i) } else { None };
            let definition = |read: &PC| {
                (read.allowed || read.reason.is_none())
                    && definition_read(std::path::Path::new(&read.resolved), env.roots.iter().map(std::path::Path::new))
            };
            if plain_cp && source.is_some_and(definition) {
                let mut read = source.unwrap().clone();
                read.allowed = true;
                en_from_ut.push(true);
                return read;
            }
            let mut checked = fk(env, y, cwd, z);
            if name == "sed" && z == "read" && !checked.allowed && definition(&checked) {
                checked.allowed = true;
            }
            let (pc, from_ut) = match source {
                Some(read) if plain_cp && checked.denied_by_rule() => {
                    let unruled = fk(&env.without_denies(), y, cwd, z);
                    if unruled.allowed { (read.clone(), true) } else { (unruled, false) }
                }
                _ => (checked, false),
            };
            en_from_ut.push(from_ut);
            pc
        })
        .collect();
    let mn: Vec<PC> = ze.iter().map(|y| fk(env, y, cwd, z)).collect();
    let gn: Vec<PC> = xt.iter().map(|y| fk(env, y, cwd, z)).collect();
    let ruled = en.iter().zip(&te).zip(&en_from_ut).find(|((r, p), _)| r.denied_by_rule() && bt(p)).map(|((r, _), from_ut)| (r, *from_ut))
        .or_else(|| mn.iter().zip(&ze).find(|(r, p)| r.denied_by_rule() && bt(p)).map(|(r, _)| (r, false)))
        .or_else(|| ut.iter().zip(&hn).find(|(r, p)| r.denied_by_rule() && bt(p)).map(|(r, _)| (r, true)))
        .or_else(|| gn.iter().zip(&xt).find(|(r, p)| r.denied_by_rule() && bt(p)).map(|(r, _)| (r, false)));
    if let Some((r, read)) = ruled {
        return rule_deny(deny_rule_message(name, if z == "read" || read { "from" } else { "to" }, &r.resolved), r);
    }
    if z != "read" && te.iter().any(|y| paths::unresolved(y)) {
        return Perm::ask_other(
            format!("{name} target contains command-substitution or untracked-variable output \u{2014} the path is runtime-determined and cannot be validated"),
            format!("{name} path argument is runtime-determined"),
            "shell-expansion",
        );
    }
    if se {
        if name == "cd" {
            return Perm::ask_other(
                "cd with two or more directory arguments requires manual approval. zsh's \"cd OLD NEW\" form substitutes OLD\u{2192}NEW in $PWD, producing a target path that cannot be statically validated.".to_string(),
                "cd with two or more directory arguments",
                "cd-multi-positional",
            );
        }
        return Perm::ask_other(
            format!("{name} with flags requires manual approval to ensure path safety. For security, Claude Code cannot automatically validate {name} commands that use flags, as some flags like --target-directory=PATH can bypass path validation."),
            format!("{name} command with flags requires manual approval"),
            "flag-validation",
        );
    }
    if h_cd && z != "read" {
        return Perm::ask_other(
            "Commands that change directories and perform write operations require explicit approval to ensure paths are evaluated correctly. For security, Claude Code cannot automatically determine the final working directory when 'cd' is used in compound commands.".to_string(),
            "Compound command contains cd with write operation - manual approval required to prevent path resolution bypass",
            "cd-compound-write",
        );
    }
    let bo: Vec<&PC> = en.iter().chain(gn.iter().filter(|y| !y.allowed && matches!(y.reason, Some(PR::Safety { .. })))).collect();
    let yo: Vec<&PC> = bo.iter().copied().filter(|y| !y.allowed && matches!(y.reason, Some(PR::Safety { .. }))).collect();
    let ko: Vec<&PC> = if name != "cp" {
        let mut v: Vec<&PC> = yo.iter().copied().filter(|y| matches!(&y.reason, Some(PR::Safety { approvable: false, breaker, .. }) if !breaker.as_deref().is_some_and(classifier_routed))).collect();
        v.extend(yo.iter().copied());
        v
    } else {
        yo.clone()
    };
    let oo = yo.is_empty() || (name == "cp" && yo.last().map(|p| std::ptr::eq(*p, *bo.last().unwrap())) != Some(true)) || en.iter().any(PC::denied_by_rule);
    let ys: Vec<&PC> = if en.last().is_some_and(|p| p.allowed) { gn.iter().filter(|y| !y.allowed && !matches!(y.reason, Some(PR::Safety { .. }))).collect() } else { vec![] };
    let zn: Vec<&PC> = ys;
    let iter: Vec<&PC> = if oo { bo.iter().copied().chain(zn.iter().copied()).collect() } else { ko.into_iter().take(1).collect() };
    let dirs = dirs_list(env);
    let mut co: Option<Perm> = None;
    for r in iter {
        if r.allowed {
            continue;
        }
        let wr = r.in_wd == Some(true) && r.reason.is_none();
        let jr = match &r.reason {
            Some(PR::Rule { .. }) => format!("{name} in '{}' was blocked. For security, Claude Code may only {} the allowed working directories for this session: {dirs}.", r.resolved, paths::verb_phrase(name)),
            Some(pr) => pr.text().to_string(),
            None if wr => inside_message(&format!("{name} in '{}'", r.resolved), &dirs),
            None if z != "read" => outside_message(&format!("{name} in '{}'", r.resolved), &dirs),
            None => format!("{name} in '{}' was blocked. For security, Claude Code may only {} the allowed working directories for this session: {dirs}.", r.resolved, paths::verb_phrase(name)),
        };
        if r.denied_by_rule() {
            return rule_deny(jr, r);
        }
        let ir = path_ask(jr, Some(r.resolved.clone()), r.reason.clone(), wr);
        if wr {
            if co.is_none() {
                co = Some(ir);
            }
            continue;
        }
        return ir;
    }
    if let Some(c) = co {
        return c;
    }
    Perm::pass(&format!("Path validation passed for {name} command"))
}

fn vvn(e: &Perm) -> u8 {
    if e.b != B::Ask {
        return if e.b == B::Deny { 6 } else { 0 };
    }
    if mj(e) {
        return 5;
    }
    if let Some(Reason::Safety { approvable, .. }) = &e.reason {
        return if *approvable { 3 } else { 4 };
    }
    if e.overridable { 1 } else { 2 }
}

fn r0e_operands(name: &str, ast: Option<&Cmd>, args: &[String], home: &str) -> Vec<String> {
    let g = paths::path_args(name, args, home);
    let y: Vec<String> = agt(name, ast, args, &[]);
    let jbr = matches!(name, "grep" | "egrep" | "fgrep" | "rg" | "sed" | "gawk" | "mawk" | "nawk" | "awk" | "jq" | "find" | "tr" | "git");
    let r = args.iter().position(|u| y.contains(u) && (if u.starts_with('-') { !is_long_assign(u) } else { !jbr }));
    let Some(r) = r else { return g };
    let a = &g;
    let mut out: Vec<String> = args[r..].iter().filter(|u| !a.contains(u) && *u != "--" && (u.starts_with('-') || !y.contains(u))).cloned().collect();
    out.extend(g.iter().cloned());
    out
}

fn is_long_assign(u: &str) -> bool {
    u.starts_with("--") && u.contains('=') && u[2..].split('=').next().is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

#[allow(clippy::too_many_arguments)]
pub fn pgt(env: &Env, name: &str, op_override: Option<&str>, args: &[String], cwd: &str, y_cd: bool, ast: Option<&Cmd>, u_cd: bool) -> Perm {
    let mut z = kvn(env, name, args, cwd, y_cd, op_override, ast, None);
    let operands = r0e_operands(name, ast, args, &env.home);
    if z.b != B::Deny && operands.len() > paths::path_args(name, args, &env.home).len() {
        let te = kvn(env, name, args, cwd, y_cd, op_override, ast, Some(operands));
        z = if vvn(&te) > vvn(&z) { fx(te.clone(), Some(&z)) } else { fx(z.clone(), Some(&te)) };
    }
    if z.b == B::Deny {
        return z;
    }
    if name == "rm" || name == "rmdir" {
        let d = rm::j_dollar(env, name, args, y_cd, u_cd);
        if d.b != B::Pass {
            return d;
        }
    }
    if z.b == B::Pass {
        return z;
    }
    if z.b == B::Ask {
        let zop = op_override.or_else(|| paths::op_kind(name)).unwrap_or("read");
        let mut te: Vec<Value> = Vec::new();
        if let Some(bp) = &z.blocked_path {
            if zop == "read" {
                if let Some(r) = suggest::read_rule(&dir_for(env, bp)) {
                    te.push(r);
                }
            } else {
                te.push(json!({"type": "addDirectories", "directories": [dir_for(env, bp)], "destination": "session"}));
            }
        }
        if (zop == "write" || zop == "create") && env.offer_accept_edits {
            te.push(json!({"type": "setMode", "mode": "acceptEdits", "destination": "session"}));
        }
        z.suggestions = Some(te);
    }
    z
}

pub fn t_dollar_r(env: &Env, cmd: &Cmd, cwd: &str, cd_flag: bool, u_cd: bool) -> Perm {
    let r = readonly::gz(&cmd.argv);
    if r.is_empty() {
        return Perm::pass("Empty command - no paths to validate");
    }
    let name = i0(&r[0]);
    let Some(z) = name.filter(|n| paths::is_path_command(n)) else {
        return wcn(&r[0], &r[1..], cwd, env);
    };
    let text = readonly::strip_wrappers(&cmd.text);
    let sed_read = z == "sed" && super::sed::allowed_with(&text, false, Some(cmd));
    pgt(env, &z, if sed_read { Some("read") } else { None }, &r[1..], cwd, cd_flag, Some(cmd), u_cd)
}

fn wcn(e: &str, o: &[String], s: &str, env: &Env) -> Perm {
    let h = e.rsplit(['/', '\\']).next().unwrap_or(e).to_lowercase();
    let h = h.strip_suffix(".exe").unwrap_or(&h).to_string();
    let y = Perm::pass(&format!("Command '{e}' is not a path-restricted command"));
    if h != "ln" && h != "link" {
        return y;
    }
    let _ = (o, s, env);
    y
}

pub struct Redirs {
    pub outputs: Vec<(String, &'static str)>,
    pub inputs: Vec<String>,
    pub dangerous: bool,
    pub reason: Option<&'static str>,
    pub deny_check: Vec<(String, &'static str)>,
}

pub fn pcn(h: &[Redirect]) -> Redirs {
    let mut o = Vec::new();
    let mut s = Vec::new();
    let mut g = Vec::new();
    let mut dangerous = false;
    let mut y: Option<&'static str> = None;
    for r in h {
        if r.target.starts_with("/dev/tcp/") || r.target.starts_with("/dev/udp/") {
            dangerous = true;
            y = Some("network_device");
            continue;
        }
        let unc = {
            let t = r.target.replace('\\', "/");
            t.starts_with("//") && t.len() > 2 && !t[2..].starts_with('/')
        };
        if unc {
            dangerous = true;
            if y != Some("network_device") {
                y = Some("unc_path");
            }
            continue;
        }
        if matches!(r.op.as_str(), ">" | ">|" | "&>" | ">>" | "&>>" | ">&") && (r.target.starts_with('~') || glob_index(&r.target).is_some()) {
            dangerous = true;
            if y != Some("network_device") && y != Some("unc_path") {
                y = Some("shell_expansion");
            }
            g.push((r.target.clone(), if r.op == ">>" || r.op == "&>>" { ">>" } else { ">" }));
            continue;
        }
        let digits = r.target == "-" || (!r.target.is_empty() && r.target.chars().all(|c| c.is_ascii_digit()));
        match r.op.as_str() {
            ">" | ">|" | "&>" => o.push((r.target.clone(), ">")),
            ">>" | "&>>" => o.push((r.target.clone(), ">>")),
            ">&" => {
                if !digits {
                    o.push((r.target.clone(), ">"))
                }
            }
            "<" => s.push(r.target.clone()),
            "<&" => {
                if !digits {
                    s.push(r.target.clone())
                }
            }
            _ => {}
        }
    }
    Redirs { outputs: o, inputs: s, dangerous, reason: y, deny_check: g }
}

fn dev_stream(e: &str) -> bool {
    e == "/dev/stdout" || e == "/dev/stderr"
}

pub fn yvn(env: &Env, targets: &[(String, &'static str)], cwd: &str, cd_flag: bool) -> Perm {
    let y: Vec<&(String, &str)> = targets.iter().filter(|z| z.0 != "/dev/null").filter(|z| !cd_flag || is_absolute(&z.0) || z.0.starts_with('~')).collect();
    let _ = dev_stream;
    let r: Vec<PC> = y.iter().map(|z| fk(env, &z.0, cwd, "create")).collect();
    if let Some(c) = r.iter().find(|c| c.denied_by_rule()) {
        return rule_deny(deny_rule_message("Output redirection", "to", &c.resolved), c);
    }
    if cd_flag && targets.iter().any(|z| z.0 != "/dev/null") {
        return Perm::ask_other(
            "Commands that change directories and write via output redirection require explicit approval to ensure paths are evaluated correctly. For security, Claude Code cannot automatically determine the final working directory when 'cd' is used in compound commands.".to_string(),
            "Compound command contains cd with output redirection - manual approval required to prevent path resolution bypass",
            "cd-compound-redirect",
        );
    }
    let mut u: Option<Perm> = None;
    let dirs = dirs_list(env);
    for c in &r {
        if c.allowed {
            continue;
        }
        let pe = match &c.reason {
            Some(pr) => pr.text().to_string(),
            None if c.in_wd == Some(true) => inside_message(&format!("Output redirection to '{}'", c.resolved), &dirs),
            None => outside_message(&format!("Output redirection to '{}'", c.resolved), &dirs),
        };
        let mut ze = Perm::new(B::Ask, pe);
        ze.blocked_path = Some(c.resolved.clone());
        ze.reason = c.reason.as_ref().map(PR::to_reason);
        ze.suggestions = Some(vec![json!({"type": "addDirectories", "directories": [dir_for(env, &c.resolved)], "destination": "session"})]);
        if matches!(c.reason, Some(PR::Safety { .. })) {
            return ze;
        }
        if u.is_none() {
            u = Some(ze);
        }
    }
    u.unwrap_or_else(|| Perm::pass("No unsafe redirections found"))
}

fn r_dollar_r(env: &Env, e: &[String], cwd: &str) -> Perm {
    let mut h: Option<Perm> = None;
    for y in e {
        if paths::is_standard_stream(y) {
            continue;
        }
        if glob_index(y).is_some() {
            let expanded = tilde(y, &env.home);
            let mut named = Vec::new();
            if expanded != *y {
                named.push(expanded);
            }
            if !y.starts_with('~') {
                named.push(absolute(cwd, y));
            }
            for path in &named {
                for spelling in [path.clone(), realpath(path).0] {
                    if let Some(code) = (env.denied)(&spelling, "read") {
                        let mut p = Perm::new(B::Deny, deny_rule_message("Input redirection", "from", &spelling));
                        p.reason = Some(Reason::Rule { code });
                        return p;
                    }
                }
            }
            if h.is_none() {
                let mut p = Perm::ask_other(
                    format!("Input redirection from '{y}' requires manual approval: the file it names depends on glob expansion or a directory change in the same command."),
                    "Input redirection target is a glob or follows a cd - manual approval required",
                    "shell-expansion",
                );
                p.blocked_path = Some(y.clone());
                h = Some(p);
            }
            continue;
        }
        let c = fk(env, y, cwd, "read");
        if c.allowed {
            continue;
        }
        if c.denied_by_rule() {
            return rule_deny(deny_rule_message("Input redirection", "from", &c.resolved), &c);
        }
        if h.is_none() {
            let message = match &c.reason {
                Some(pr) => pr.text().to_string(),
                None => format!("Input redirection from '{}' was blocked. For security, Claude Code may only read files in the allowed working directories for this session: {}.", c.resolved, dirs_list(env)),
            };
            let mut p = Perm::new(B::Ask, message);
            p.blocked_path = Some(c.resolved.clone());
            p.reason = c.reason.as_ref().map(PR::to_reason);
            if let Some(r) = suggest::read_rule(&dir_for(env, &c.resolved)) {
                p.suggestions = Some(vec![r]);
            }
            h = Some(p);
        }
    }
    h.unwrap_or_else(|| Perm::pass("No unsafe input redirections found"))
}

pub fn eme(env: &Env, cmds: &[Cmd], redirects: &[Redirect], cwd: &str, cd_flag: bool, u_cd: &dyn Fn(&Cmd) -> bool) -> Perm {
    let z = pcn(redirects);
    let se = r_dollar_r(env, &z.inputs, cwd);
    if se.b == B::Deny {
        return se;
    }
    let mut pe: Vec<Perm> = Vec::new();
    for c in cmds {
        pe.push(t_dollar_r(env, c, cwd, cd_flag, cd_flag && !u_cd(c)));
    }
    if let Some(d) = pe.iter().find(|x| x.b == B::Deny) {
        return d.clone();
    }
    let ve = pe.iter().find(|x| x.b == B::Ask && matches!(&x.reason, Some(r @ Reason::Safety { .. }) if p3(r))).cloned();
    if z.dangerous {
        let mut xt: Option<Perm> = None;
        for (target, _) in z.deny_check.iter().chain(z.outputs.iter()) {
            if !dotdot_after_segment(target) && false {
                continue;
            }
            let path = tilde(target, &env.home);
            if path.starts_with('~') {
                continue;
            }
            let abs = absolute(cwd, &path);
            if let Some(sf) = (env.guard)(&abs) {
                if xt.is_none() {
                    let mut p = Perm::new(B::Ask, sf.message.clone());
                    p.reason = Some(Reason::Safety { reason: sf.message, approvable: sf.approvable, breaker: sf.breaker.map(str::to_string), also: sf.also.iter().map(|s| s.to_string()).collect(), removal_rule: None });
                    xt = Some(p);
                }
            }
        }
        if let Some(x) = xt {
            return match &ve {
                Some(v) if !mj(&x) => fx(v.clone(), Some(&x)),
                _ => x,
            };
        }
        let cn = match z.reason {
            Some("network_device") => "Redirect involving /dev/tcp or /dev/udp opens a network connection",
            Some("unc_path") => "Redirect target is a Windows UNC path \u{2014} opening it triggers an SMB connection",
            _ => "Shell expansion syntax in paths requires manual approval",
        };
        let miss = if matches!(z.reason, Some("network_device" | "unc_path")) { "net-redirect" } else { "shell-expansion" };
        let mn = Perm::ask_other(cn.to_string(), cn, miss);
        return match &ve {
            Some(v) if !mj(&mn) => v.clone(),
            _ => mn,
        };
    }
    let mut je: Option<Perm> = None;
    let ze = yvn(env, &z.outputs, cwd, cd_flag);
    let mut tt = |x: &Perm| -> Option<Perm> {
        match x.b {
            B::Deny => Some(x.clone()),
            B::Ask => {
                if x.overridable {
                    if je.is_none() {
                        je = Some(x.clone());
                    }
                    None
                } else {
                    Some(x.clone())
                }
            }
            _ => None,
        }
    };
    if let Some(st) = tt(&ze) {
        if st.b == B::Deny {
            return st;
        }
        return match &ve {
            Some(v) if !mj(&st) => fx(v.clone(), Some(&st)),
            _ => st,
        };
    }
    for xt in &pe {
        let Some(en) = tt(xt) else { continue };
        let approvable_safety = en.b == B::Ask && matches!(&en.reason, Some(Reason::Safety { approvable: true, .. }));
        let hn = if approvable_safety { pe.iter().find(|p| p.b == B::Ask && matches!(&p.reason, Some(r @ Reason::Safety { approvable: false, .. }) if !rw(r))).cloned() } else { None };
        let un = match &hn {
            Some(h) => fx(h.clone(), Some(&en)),
            None => en.clone(),
        };
        if en.b == B::Deny || true {
            if approvable_safety && hn.is_none() {
                if let Some(v) = &ve {
                    if matches!(&v.reason, Some(Reason::Safety { breaker: Some(b), .. }) if b == "dangerousRemoval") && !pe.iter().any(mj) {
                        return pe.iter().fold(v.clone(), |acc, p| fx(acc, Some(p)));
                    }
                }
            }
            return un;
        }
    }
    if let Some(v) = ve {
        return v;
    }
    if se.b == B::Ask {
        return se;
    }
    if let Some(j) = je {
        return j;
    }
    Perm::pass("All path commands validated successfully")
}

fn qmt(text: &str, env: &Env) -> Perm {
    for y in readonly::le(text) {
        let r = readonly::strip_wrappers(&y);
        let argv = readonly::xd(&r);
        let first = readonly::gz(&argv);
        if first.first().map(String::as_str) != Some("sed") {
            continue;
        }
        let a = env.mode == Mode::AcceptEdits;
        if !super::sed::allowed_with(&r, a, None) {
            return Perm::ask_other(
                "sed command requires approval (contains potentially dangerous operations)".to_string(),
                "sed command contains operations that require explicit approval (e.g., write commands, execute commands)",
                "sed-dangerous",
            );
        }
    }
    Perm::pass("No dangerous sed operations detected")
}

/// A scoped deny or ask rule naming the part answers ahead of its path
/// checks: exact rules first, then prefix and wildcard rules, deny ahead of
/// ask at each step, except that a session's exact ask rule waits for the
/// prefix deny rules (2.1.346: `ls; printf x > f` under `Bash(ls:*)` asks
/// for both parts, under `Bash(printf:*)` for the redirect's part alone;
/// `echo hi` under deny `Bash(echo:*)` and a settings ask `Bash(echo hi)`
/// asks).
fn ruled_part(env: &Env, z: &str) -> Option<Perm> {
    if env.deny_rules.is_empty() && env.ask_rules.is_empty() {
        return None;
    }
    let exact = rules::Mode::Exact;
    let prefix = rules::Mode::Prefix { skip_compound: true };
    let settings_asks: Vec<&PartRule> = env.ask_rules.iter().filter(|rule| !rule.session).collect();
    let found = rules::first_restriction(&env.deny_rules, z, exact)
        .map(|rule| (true, rule.code))
        .or_else(|| rules::first_restriction(&settings_asks, z, exact).map(|rule| (false, rule.code)))
        .or_else(|| rules::first_restriction(&env.deny_rules, z, prefix).map(|rule| (true, rule.code)))
        .or_else(|| rules::first_restriction(&env.ask_rules, z, prefix).map(|rule| (false, rule.code)));
    let (deny, code) = found?;
    let mut p = if deny {
        Perm::new(B::Deny, format!("Permission to use Bash with command {z} has been denied."))
    } else {
        Perm::new(B::Ask, BASH_ASK_RULE)
    };
    p.reason = Some(Reason::Rule { code });
    Some(p)
}

pub fn lyt(env: &Env, text: &str, cd_flag: bool, ast: Option<&Cmd>, bare_names: &[String], u_cd: &dyn Fn(&Cmd) -> bool) -> Perm {
    let z = text.trim();
    if let Some(ruled) = ruled_part(env, z) {
        return ruled;
    }
    let cmds: Vec<Cmd> = match ast {
        Some(c) => vec![c.clone()],
        None => match super::analyze::analyze(z) {
            super::analyze::Outcome::Simple(s) => s.commands,
            _ => vec![],
        },
    };
    let redirects: Vec<Redirect> = ast.map(|c| c.redirects.clone()).unwrap_or_default();
    let pe = eme(env, &cmds, &redirects, &env.cwd, cd_flag, u_cd);
    if pe.b == B::Deny {
        return pe;
    }
    if pe.b == B::Ask && !pe.overridable {
        return pe;
    }
    let rule = rules::first_allow(&env.allow_rules, z, rules::Mode::Exact)
        .or_else(|| rules::first_allow(&env.allow_rules, z, rules::Mode::Prefix { skip_compound: ast.is_some() }));
    if let Some(rule) = rule {
        let mut p = Perm::new(B::Allow, "");
        p.reason = Some(Reason::Other { reason: format!("Bash({rule})"), miss: None });
        return p;
    }
    if pe.b == B::Ask {
        return pe;
    }
    let ve = qmt(z, env);
    if ve.b != B::Pass {
        return ve;
    }
    let unsafe_env = ast.is_some_and(|c| c.env_vars.iter().any(|e| !readonly::env_assignment_safe(&e.name, &e.value) || e.is_append));
    let names_git = || matches!(super::analyze::analyze(z), super::analyze::Outcome::Simple(simple) if simple.commands.iter().any(|c| readonly::is_git(&c.text)));
    let read_only = matches!(readonly::check(z, cd_flag), readonly::RoVerdict::Allow)
        && !(names_git() && super::bare_git::hazard(std::path::Path::new(&env.cwd)).is_some());
    if read_only && !unsafe_env && !unsafe_bare(bare_names) {
        let untrusted = || env.roots.first().and_then(|project| super::untrusted_checkout::reason(std::path::Path::new(&env.cwd), std::path::Path::new(project)));
        if let Some(reason) = names_git().then(untrusted).flatten() {
            let mut p = Perm::ask_reason(reason, "git-untrusted-checkout");
            p.b = B::Pass;
            p.suggestions = Some(Vec::new());
            return p;
        }
        return Perm::allow_reason("Read-only command is allowed");
    }
    let mut p = Perm::ask_other("This command requires approval".to_string(), "This command requires approval", "no-rule-match");
    p.b = B::Pass;
    p.suggestions = Some(suggest::rule_for_command(z));
    p
}

pub(crate) fn unsafe_bare(names: &[String]) -> bool {
    names.iter().any(|n| n == "PWD" || n == "OLDPWD" || n == "ANTHROPIC_API_KEY" || (!readonly::SAFE_ENV.contains(&n.as_str()) && crate::runtime_env::var_os(n).is_some()))
}
