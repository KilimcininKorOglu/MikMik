use super::jsre::{lre, Re};
use super::parser::{self, dollar_non_ascii, misreading_text};
use super::{Node, N};
use std::collections::HashSet;
use std::rc::Rc;

pub const CMDSUB: &str = "__CMDSUB_OUTPUT__";
pub const TRACKED: &str = "__TRACKED_VAR__";
pub const UNCERTAIN: &str = "__UNCERTAIN_VAR__";
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Tc {
    pub reason: String,
    pub node_type: Option<String>,
    pub differential: bool,
    pub divergent_shape: bool,
    pub keeps_removal_verdict: bool,
    pub after_heredoc_delimiter: bool,
}

impl Tc {
    pub fn new(reason: impl Into<String>) -> Tc {
        Tc { reason: reason.into(), ..Default::default() }
    }
    fn node(mut self, t: impl Into<String>) -> Tc {
        self.node_type = Some(t.into());
        self
    }
    fn diff(mut self) -> Tc {
        self.differential = true;
        self
    }
    fn divergent(mut self) -> Tc {
        self.divergent_shape = true;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
    pub is_append: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Redirect {
    pub op: String,
    pub target: String,
    pub fd: Option<f64>,
    pub target_source_literal: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Cmd {
    pub argv: Vec<String>,
    pub env_vars: Vec<EnvVar>,
    pub redirects: Vec<Redirect>,
    pub text: String,
    pub has_unquoted_glob: bool,
    pub argv_source_literal: Option<bool>,
    pub carve_out_may_desync_quote_scan: bool,
    pub argv_unquoted_glob: Option<Vec<bool>>,
    pub operand_appends: bool,
    pub and_chain_operand: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Simple {
    pub commands: Vec<Cmd>,
    pub bare_assignment_names: Vec<String>,
    pub has_loop: bool,
    pub uses_assigned_value: bool,
    pub for_word_may_reach_network: bool,
    pub reads_unset_pid: bool,
    pub declaration_prefixes: Option<usize>,
    pub declaration_prefix_bash_keeps: Option<Vec<bool>>,
    pub uncertain_write: bool,
    pub later_loop_passes_differ: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Simple(Simple),
    Complex(Tc),
}

pub type Res<T> = Result<T, Tc>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OMap(Vec<(String, String)>);

impl OMap {
    pub fn get(&self, k: &str) -> Option<&String> {
        self.0.iter().find(|(a, _)| a == k).map(|(_, v)| v)
    }
    pub fn has(&self, k: &str) -> bool {
        self.get(k).is_some()
    }
    pub fn set(&mut self, k: &str, v: String) {
        if let Some(e) = self.0.iter_mut().find(|(a, _)| a == k) {
            e.1 = v;
        } else {
            self.0.push((k.to_string(), v));
        }
    }
    pub fn delete(&mut self, k: &str) {
        self.0.retain(|(a, _)| a != k);
    }
    pub fn keys(&self) -> Vec<String> {
        self.0.iter().map(|(a, _)| a.clone()).collect()
    }
    pub fn entries(&self) -> Vec<(String, String)> {
        self.0.clone()
    }
}

pub fn has_placeholder(e: &str) -> bool {
    e.contains(CMDSUB) || e.contains(TRACKED) || e.contains(UNCERTAIN)
}

pub fn display_placeholders(e: &str) -> String {
    e.replace(CMDSUB, "$(\u{2026})").replace(TRACKED, "${\u{2026}}")
}

fn strip_placeholders(e: &str) -> String {
    e.replace(CMDSUB, "").replace(TRACKED, "")
}

lre!(re_bgt, r"[\x00-\x08\x0B-\x1F\x7F]", "");
lre!(re_kit, r"[\u00A0\u1680\u2000-\u200B\u2028\u2029\u202F\u205F\u3000\uFEFF]", "");
lre!(re_mr, r"\\[ \t\n]", "");
lre!(re_nsr, r"(?:^|[^ \t\\])(?:\\\\)*\\\n|[ \t](?:\\\\)+\\\n|\\[ \t]\\\n", "");
lre!(re_dr, r"\\[ \t]|(?:^|[^ \t\\])(?:\\\\)*\\\n|[ \t](?:\\\\)+\\\n|\\[ \t]\\\n", "");
lre!(re_afs, r"~\[", "");
lre!(re_lfs, r"(?:^|[\s;&|])=[a-zA-Z_]", "");
lre!(re_hbi, r"<\d*-\d*>", "");
lre!(re_wr, r#"\{[^{}]*['"]"#, "");
lre!(re_ot, r"\{[^{]*\\\}", "");
lre!(re_at, r"\{[^{}]*\\\{", "");
lre!(re_ifs, r"(?:^|[^\\])(?:\\\\)*(?:[`$]|[<>=]\()", "");
lre!(re_mbi, r#"(?:^|[^\\])(?:\\\\)*['"]"#, "");
lre!(re_name, r"^[A-Za-z_][A-Za-z0-9_]*$", "");
lre!(re_name_f, r"^[A-Za-z_][\w.:-]*$", "");
lre!(re_dash, r"^[-+]", "");

lre!(re_glob_class, r"[*?[]", "");
lre!(re_glob_ne, r"[*?]|\[[^\[\]]*\]", "");

fn ch(c: &[char], i: usize) -> char {
    c.get(i).copied().unwrap_or('\0')
}
fn is_delim_start(m: char) -> bool {
    matches!(m, ' ' | '\t' | '\n' | ';' | '|' | '&' | '(' | ')' | '<' | '>')
}

pub fn mask_quoted_braces(e: &str) -> String {
    let c: Vec<char> = e.chars().collect();
    let Some(t) = c.iter().rposition(|&x| x == '{') else { return e.to_string() };
    let mut n: Vec<usize> = Vec::new();
    let (mut r, mut i, mut s, mut o) = (false, false, false, true);
    let mut a = 0usize;
    while a <= t {
        let m = ch(&c, a);
        if s {
            if m == '\\' && matches!(ch(&c, a + 1), '`' | '\\' | '$') {
                a += 2;
            } else {
                if m == '`' {
                    s = false;
                } else if m == '{' {
                    n.push(a);
                }
                a += 1;
            }
        } else if r {
            if m == '\'' {
                r = false;
            } else if m == '{' {
                n.push(a);
            }
            a += 1;
        } else if i {
            if m == '\\' && matches!(ch(&c, a + 1), '"' | '\\' | '`') {
                a += 2;
            } else if m == '`' {
                s = true;
                a += 1;
            } else {
                if m == '"' {
                    i = false;
                } else if m == '{' {
                    n.push(a);
                }
                a += 1;
            }
        } else if m == '\\' && a + 1 < c.len() {
            if ch(&c, a + 1) != '\n' {
                o = false;
            }
            a += 2;
        } else if m == '#' && o {
            while a < c.len() && c[a] != '\n' {
                a += 1;
            }
            o = true;
        } else if m == '`' {
            s = true;
            o = false;
            a += 1;
        } else {
            if m == '\'' {
                r = true;
            } else if m == '"' {
                i = true;
            }
            o = is_delim_start(m);
            a += 1;
        }
    }
    let mut u = String::new();
    let mut d = 0;
    for m in n {
        u.extend(c[d..m].iter());
        u.push(' ');
        d = m + 1;
    }
    u.extend(c[d.min(c.len())..].iter());
    u
}

pub fn has_unquoted_glob(e: &str) -> bool {
    if !re_glob_class().is_match(e) {
        return false;
    }
    let c: Vec<char> = e.chars().collect();
    let (mut t, mut n, mut r, mut i) = (false, false, false, true);
    let mut s = 0usize;
    while s < c.len() {
        let o = c[s];
        if r {
            if o == '\\' && matches!(ch(&c, s + 1), '`' | '\\' | '$') {
                s += 2;
            } else {
                if o == '`' {
                    r = false;
                }
                s += 1;
            }
        } else if t {
            if o == '\'' {
                t = false;
            }
            s += 1;
        } else if n {
            if o == '\\' && matches!(ch(&c, s + 1), '"' | '\\' | '`') {
                s += 2;
            } else if o == '`' {
                r = true;
                s += 1;
            } else {
                if o == '"' {
                    n = false;
                }
                s += 1;
            }
        } else if o == '\\' && s + 1 < c.len() {
            if ch(&c, s + 1) != '\n' {
                i = false;
            }
            s += 2;
        } else if o == '#' && i {
            while s < c.len() && c[s] != '\n' {
                s += 1;
            }
            i = true;
        } else if o == '`' {
            r = true;
            i = false;
            s += 1;
        } else {
            if o == '*' || o == '?' || o == '[' {
                return true;
            }
            if o == '\'' {
                t = true;
            } else if o == '"' {
                n = true;
            }
            i = is_delim_start(o);
            s += 1;
        }
    }
    false
}

fn glob_text(e: &str) -> bool {
    re_glob_ne().is_match(e)
}

pub fn may_glob(e: &Cmd) -> bool {
    let t = &e.argv_unquoted_glob;
    if e.carve_out_may_desync_quote_scan || (t.is_none() && e.argv.iter().any(|a| has_placeholder(a))) {
        return e.argv.iter().any(|a| glob_text(a)) || e.redirects.iter().any(|r| r.op != "<<" && r.op != "<<<" && glob_text(&r.target));
    }
    let Some(t) = t else { return false };
    if t.len() != e.argv.len() {
        return e.argv.iter().any(|a| glob_text(a));
    }
    e.argv.iter().enumerate().any(|(i, r)| glob_text(r) && (t[i] || has_placeholder(r)))
}

fn has_type(e: &Node, t: &str) -> bool {
    e.ty == t || e.children.iter().any(|n| has_type(n, t))
}

fn bytes_str(text: &str, a: usize, b: usize) -> String {
    let bytes = text.as_bytes();
    let b = b.min(bytes.len());
    if a >= b {
        return String::new();
    }
    String::from_utf8_lossy(&bytes[a..b]).into_owned()
}

lre!(re_swo_ws, r"\s", "");
lre!(re_flag_head, r"^[-+]", "");
lre!(re_z_quoted, r#"^\$?(['"])([-+][^'"]*)\1$"#, "");
lre!(re_z_esc, r"^\\[-+]", "");
lre!(re_oe_ief, r"[iEF]", "");
lre!(re_oe_num, r#"^[A-Za-z_][\w.-]*=(?:(['"]?)[0-9+\-*\/% ().]*\1|\([0-9+\-*\/% ().\s]*\))$"#, "");
lre!(re_oe_plain, r#"^[A-Za-z_][\w.-]*(?:\+?=(?:(['"]?)[\w.\/ -]*\1|\([\w\s.\/-]*\)))?$"#, "");

fn brace_expansion_word(e: &str) -> bool {
    let mut parts: Vec<&str> = Vec::new();
    let mut last = 0;
    for (s, en) in re_swo_ws().find_all(e) {
        parts.push(&e[last..s]);
        last = en;
    }
    parts.push(&e[last..]);
    parts.iter().any(|t| {
        let n = t.find('{');
        let r = t.rfind('}');
        let i = match (n, r) {
            (Some(n), Some(r)) if r >= n => &t[n + 1..r],
            _ => "",
        };
        i.contains(',') || i.contains("..")
    })
}

fn flag_text(e: &str) -> String {
    if let Some(c) = re_z_quoted().captures(e) {
        return c.get(2).map(|m| m.as_str().to_string()).unwrap_or_default();
    }
    if re_z_esc().is_match(e) {
        return e[1..].to_string();
    }
    e.to_string()
}

fn operands_plain(e: &Node) -> bool {
    let t: String = e.children.iter().map(|i| flag_text(&i.text)).filter(|i| re_flag_head().is_match(i)).collect::<Vec<_>>().join("");
    let r = if re_oe_ief().is_match(&t) { re_oe_num() } else { re_oe_plain() };
    e.children.iter().enumerate().all(|(s, i)| s == 0 || re_flag_head().is_match(&flag_text(&i.text)) || r.is_match(&i.text))
}

fn has_ansi_c(e: &Node) -> bool {
    e.ty == "ansi_c_string" || e.children.iter().any(|t| has_ansi_c(t))
}

lre!(re_et_a, r#"\$(['"])"#, "");
lre!(re_et_b, r#"["'\\]"#, "");
fn unquote_word(e: &str) -> String {
    let a = re_et_a().replace_all(e, "$1");
    re_et_b().replace_all(&a, "")
}

const SUBST_TYPES: [&str; 5] = ["command_substitution", "process_substitution", "arithmetic_expansion", "expansion", "simple_expansion"];
const DOLLAR_UNDERSCORE: &str = "$_";

fn text_with_placeholders(e: &Node) -> String {
    let mut t: Vec<(usize, usize)> = Vec::new();
    fn walk(o: &Node, base: usize, t: &mut Vec<(usize, usize)>) {
        for a in &o.children {
            if SUBST_TYPES.contains(&a.ty.as_str()) {
                t.push((a.start - base, a.end - base));
            } else {
                walk(a, base, t);
            }
        }
    }
    walk(e, e.start, &mut t);
    if t.is_empty() {
        return e.text.clone();
    }
    t.sort_by_key(|x| x.0);
    let r = e.text.as_bytes();
    let mut i = String::new();
    let mut s = 0usize;
    for (o, a) in t {
        if o < s || a > r.len() {
            return e.text.clone();
        }
        i.push_str(&String::from_utf8_lossy(&r[s..o]));
        i.push_str(DOLLAR_UNDERSCORE);
        s = a;
    }
    i.push_str(&String::from_utf8_lossy(&r[s..]));
    i
}

lre!(re_yn_strip, r"\$\(\(?|[<>]\(", "");
fn expansion_with_paren(e: &Node) -> bool {
    if e.ty == "expansion" && re_yn_strip().replace_all(&e.text, "").contains('(') {
        return true;
    }
    e.children.iter().any(|t| expansion_with_paren(t))
}

lre!(re_me_a, r"^['\x22]", "");
lre!(re_me_name_f, r#"^[A-Za-z_][\w.:-]*['"]?$"#, "");
lre!(re_me_name, r#"^[A-Za-z_]\w*['"]?$"#, "");
lre!(re_me_digits, r"^\d+$", "");
lre!(re_me_dollar_ansi, r"\$'.", "");
lre!(re_me_lead, r#"^[\\'"]"#, "");
lre!(re_me_dq, r#"^\$['"]"#, "");

fn plain_name_operand(e: &Node, t: bool) -> bool {
    if e.ty == "number" || re_me_digits().is_match(&e.text) {
        return true;
    }
    let n = text_with_placeholders(e);
    if e.ty != "raw_string" && e.ty != "string" && brace_expansion_word(&mask_quoted_braces(&n)) {
        return false;
    }
    let r: String = if re_me_a().is_match(&n) { n.chars().skip(1).collect() } else { n.clone() };
    let i = r.find('=');
    let s0 = match i {
        None => r.as_str(),
        Some(i) => &r[..i],
    };
    let s = s0.strip_suffix('+').unwrap_or(s0);
    if !(if t { re_me_name_f() } else { re_me_name() }).is_match(s) {
        return false;
    }
    let Some(i) = i else { return true };
    let found = e.children.iter().enumerate().find(|(m, d)| *m >= 2 && d.ty != "=" && d.ty != "+=");
    if found.map(|(_, d)| d.ty.as_str()) == Some("array") {
        return true;
    }
    if has_ansi_c(e) || re_me_dollar_ansi().is_match(&n) {
        return false;
    }
    if expansion_with_paren(e) {
        return false;
    }
    let mut u: String = r[i + 1..].to_string();
    loop {
        if re_me_lead().is_match(&u) {
            u = u.chars().skip(1).collect();
        } else if re_me_dq().is_match(&u) {
            u = u.chars().skip(2).collect();
        } else if u.starts_with(DOLLAR_UNDERSCORE) {
            u = u[DOLLAR_UNDERSCORE.len()..].to_string();
        } else {
            break;
        }
    }
    !u.starts_with('(')
}

fn name_part(e: &str) -> String {
    let c: Vec<char> = e.chars().collect();
    let mut t = 0i64;
    let mut n: Option<char> = None;
    let r = if c.first() == Some(&'\'') || c.first() == Some(&'"') { Some(c[0]) } else { None };
    let mut i = if r.is_none() { 0 } else { 1 };
    while i < c.len() {
        let s = c[i];
        if let Some(q) = n {
            if s == q {
                n = None;
            }
        } else if (s == '\'' || s == '"') && Some(s) != r {
            n = Some(s);
        } else if s == '[' {
            t += 1;
        } else if s == ']' && t > 0 {
            t -= 1;
        } else if s == '=' && t == 0 {
            return c[..i].iter().collect();
        }
        i += 1;
    }
    e.to_string()
}

lre!(re_vt_bs_alpha, r"^\\[A-Za-z_]", "");
lre!(re_vt_bracket, r"\[[\s\S]*$", "");
fn plain_variable_word(e: &str, t: bool, n: bool) -> bool {
    let mut r = name_part(e);
    let i = e.chars().next();
    if i == Some('\'') || i == Some('"') {
        r = r.chars().skip(1).collect();
        if r.ends_with(i.unwrap()) {
            r.pop();
        }
    } else if re_vt_bs_alpha().is_match(&r) {
        r = r.chars().skip(1).collect();
    }
    if n && (i == Some('\'') || i == Some('"')) {
        let q = i.unwrap();
        let s = e.find('[');
        let o = e.get(1..).and_then(|rest| rest.find(q)).map(|k| k + 1);
        if let (Some(s), Some(o)) = (s, o) {
            if s > 0 && o > s {
                r = re_vt_bracket().replace_all(&r, "");
            }
        }
    }
    if r.ends_with('+') {
        r.pop();
    }
    re_name().is_match(&r) || (t && re_name_f().is_match(&r))
}

lre!(re_hr, r"^[-+].*[aAiluEFLRZ]", "");
lre!(re_t_flag, r"^[-+].*[nialuAEFLRZ]", "");
lre!(re_ur, r"[nialuAEFLRZ]", "");
lre!(re_zr, r"[aAiluEFLRZ]", "");
lre!(re_gbi, r"^(?:builtin|command|exec|time|coproc|noglob|nocorrect|-)$", "");
lre!(re_cfs, r"^(?:declare|typeset|local|export|readonly|unset|integer|float|private)$", "");
lre!(re_export_readonly, r"^(?:export|readonly)$", "");
lre!(re_decl_set, r"^(?:declare|typeset|local|export)$", "");
lre!(re_decl3, r"^(?:declare|typeset|local)$", "");
lre!(re_flag_f, r"^[-+][A-Za-z]*[fF]", "");
lre!(re_ansi_flag, r"^\$'[-+]", "");
lre!(re_assign_head2, r#"^['"]?[A-Za-z_]\w*="#, "");
lre!(re_sub_escape, r#"['\\]"#, "");
lre!(re_dollar_quote_lead, r#"^['"]?\$"#, "");
lre!(re_bracket_quote, r#"[\[`'"]"#, "");
lre!(re_cmd_flag_pv, r"^-[pP]*[vV]", "");
lre!(re_exec_a, r"^-[cl]*a$", "");
lre!(re_decl_prefix_ok, r"^(?:declare|typeset|local|private)$", "");
lre!(re_export_ro, r"^(?:export|readonly)$", "");
lre!(re_decl_all_names, r"^(?:declare|typeset|local|integer|float|private)$", "");
lre!(re_bs_quote, r#"[\\'"]"#, "");
lre!(re_lead_quote, r#"^['"]"#, "");
lre!(re_trail_quote, r#"['"]$"#, "");

fn child_text(e: &Node, i: usize) -> String {
    e.children.get(i).map(|c| c.text.clone()).unwrap_or_default()
}

fn declaration_scan(e: &N) -> Option<Tc> {
    if e.ty == "declaration_command" || e.ty == "unset_command" {
        let head = child_text(e, 0);
        if e.ty == "declaration_command" {
            let flag_re = if re_export_readonly().is_match(&head) { re_hr() } else { re_t_flag() };
            if e.children.iter().any(|s| flag_re.is_match(&flag_text(&s.text))) && !operands_plain(e) {
                let h = if head.is_empty() { "declare".to_string() } else { head.clone() };
                return Some(Tc::new(format!("{h} with a flag that changes assignment semantics and an operand it would evaluate")).diff());
            }
        }
        let head_or_ty = if e.children.first().is_some() { head.clone() } else { e.ty.clone() };
        let t = e.ty == "unset_command" || re_decl_set().is_match(&head);
        let n = re_decl3().is_match(&head);
        let r = e.children.iter().any(|s| re_flag_f().is_match(&flag_text(&s.text)));
        let mut prev: Option<&N> = None;
        for (s, o) in e.children.iter().enumerate() {
            if s > 1 {
                if let Some(i) = prev {
                    if o.ty != "variable_assignment" && o.start == i.end {
                        return Some(Tc::new(format!("{head_or_ty} operand '{}{}' is split across adjacent quoted segments \u{2014} the shell joins them into one word the analyzer cannot verify", i.text, o.text)).diff());
                    }
                }
            }
            if s > 0 && o.ty == "ansi_c_string" && re_ansi_flag().is_match(&o.text) {
                return Some(Tc::new(format!("{head_or_ty} flag {} \u{2014} a $'\u{2026}' flag word the shell decodes", o.text)).diff());
            }
            if s > 0 && !re_flag_head().is_match(&flag_text(&o.text)) {
                let a = matches!(o.ty.as_str(), "word" | "raw_string" | "concatenation" | "variable_name" | "number");
                if o.ty == "ansi_c_string" && (t || head == "readonly") {
                    return Some(Tc::new(format!("{head_or_ty} operand {} \u{2014} a $'\u{2026}' word the shell decodes, which may carry a subscript the parser cannot read", o.text)).diff());
                }
                if n {
                    if !plain_name_operand(o, r) {
                        let h = if head.is_empty() { "declare".to_string() } else { head.clone() };
                        return Some(Tc::new(format!("{h} operand '{}' is not a plain NAME with an inert value \u{2014} the shell may re-parse it as a subscript, an expanded name or a compound assignment", o.text)).diff());
                    }
                    prev = Some(o);
                    continue;
                }
                let u = name_part(&o.text);
                let d = re_assign_head2().is_match(&o.text);
                let m = if a {
                    (t && u.contains('[')) || (if d { u.chars().skip(1).collect::<String>().contains('\\') } else { o.text.chars().skip(1).collect::<String>().contains('\\') })
                } else {
                    o.ty == "string" && (if d { u.contains('\\') } else { o.text.contains('\\') })
                };
                let y = o.ty == "variable_assignment" && re_sub_escape().is_match(&name_part(&o.text));
                let h = a && t && re_dollar_quote_lead().is_match(&u) && re_bracket_quote().is_match(&o.text);
                if m || y || h {
                    return Some(Tc::new(format!("{head_or_ty} operand '{}' carries a subscript or escape the shell evaluates \u{2014} the parser read it as literal text", o.text)).diff());
                }
                let bad = if o.ty == "variable_name" {
                    !(re_name().is_match(&o.text) || (r && re_name_f().is_match(&o.text)))
                } else {
                    (matches!(o.ty.as_str(), "word" | "concatenation" | "raw_string") || (o.ty == "string" && name_part(&o.text) != o.text))
                        && !plain_variable_word(&o.text, r, head == "readonly")
                };
                if bad {
                    return Some(Tc::new(format!("{head_or_ty} operand '{}' is not a plain variable name \u{2014} the shell expands or matches it before assigning", o.text)).diff());
                }
            }
            prev = Some(o);
        }
    }
    if e.ty == "command" {
        let t = e.children.iter().find(|i| i.ty == "command_name");
        let n: i64 = match t {
            None => -1,
            Some(t) => e.children.iter().position(|c| Rc::ptr_eq(c, t)).map(|p| p as i64).unwrap_or(-1),
        };
        let r: Vec<N> = e.children.iter().enumerate().filter(|(s, i)| (*s as i64) > n && i.ty != "command_name").map(|(_, i)| i.clone()).collect();
        if let Some(t) = t {
            if has_ansi_c(t) && r.iter().any(|d| !re_flag_head().is_match(&flag_text(&d.text))) {
                return Some(Tc::new(format!("command head {} \u{2014} a $'\u{2026}' word the shell decodes before looking the command up", t.text)).diff());
            }
            let mut i = unquote_word(&t.text);
            let mut s: Vec<N> = r.clone();
            let mut o = false;
            let mut a = false;
            while re_gbi().is_match(&i) && !s.is_empty() {
                o = true;
                while !s.is_empty() && flag_text(&s[0].text).starts_with('-') {
                    let d = flag_text(&s[0].text);
                    if i == "command" && re_cmd_flag_pv().is_match(&d) {
                        a = true;
                    }
                    let drop = if i == "exec" && re_exec_a().is_match(&d) { 2 } else { 1 };
                    s = s.into_iter().skip(drop).collect();
                }
                if !a && !s.is_empty() && has_ansi_c(&s[0]) && s.iter().skip(1).any(|d| !re_flag_head().is_match(&flag_text(&d.text))) {
                    return Some(Tc::new(format!("command head {} after {i} \u{2014} a $'\u{2026}' word the shell decodes before looking the command up", s[0].text)).diff());
                }
                i = if !s.is_empty() { unquote_word(&s[0].text) } else { String::new() };
                s = s.into_iter().skip(1).collect();
            }
            let u = o || unquote_word(&t.text) != t.text || re_cfs().is_match(&t.text);
            if !a && u && re_cfs().is_match(&i) {
                let d = i == "integer" || i == "float";
                let mut kids: Vec<N> = vec![t.clone()];
                if d {
                    kids.push(Rc::new(Node { ty: t.ty.clone(), text: "-i".into(), start: t.start, end: t.end, children: t.children.clone(), misreading: None, keyword_after_prefix: false }));
                }
                kids.extend(s.iter().cloned());
                let m = Node { ty: e.ty.clone(), text: e.text.clone(), start: e.start, end: e.end, children: kids, misreading: None, keyword_after_prefix: false };
                let y: String = s.iter().map(|p| flag_text(&p.text)).filter(|p| re_flag_head().is_match(p)).collect::<Vec<_>>().join("");
                let h = d || (re_decl_prefix_ok().is_match(&i) && re_ur().is_match(&y)) || (re_export_ro().is_match(&i) && re_zr().is_match(&y));
                let f: Vec<&N> = s.iter().filter(|p| !re_flag_head().is_match(&flag_text(&p.text))).collect();
                let c = y.contains('f') || y.contains('F');
                let mut x = (h && !operands_plain(&m)) || s.iter().any(|p| p.ty == "ansi_c_string" && re_ansi_flag().is_match(&p.text));
                if re_decl_all_names().is_match(&i) {
                    x = x || f.iter().any(|p| !plain_name_operand(p, c));
                } else {
                    x = x || f.iter().any(|p| {
                        if p.ty == "ansi_c_string" {
                            return true;
                        }
                        let g = name_part(&p.text);
                        let stripped = re_trail_quote().replace_all(&re_lead_quote().replace_all(&g, ""), "");
                        re_bs_quote().is_match(&stripped)
                            || (i != "readonly" && g.contains('['))
                            || re_dollar_quote_lead().is_match(&g)
                            || ((matches!(p.ty.as_str(), "word" | "concatenation" | "raw_string") || (p.ty == "string" && name_part(&p.text) != p.text))
                                && !plain_variable_word(&p.text, c, i == "readonly"))
                    });
                }
                if x {
                    let shown = if o { format!("{} \u{2026}", t.text) } else { t.text.clone() };
                    return Some(Tc::new(format!("{i} spelled '{shown}' with an operand the shell would evaluate \u{2014} the parser did not read this as a declaration")).diff());
                }
            }
        }
    }
    for t in &e.children {
        if let Some(n) = declaration_scan(t) {
            return Some(n);
        }
    }
    None
}

lre!(re_ss, r"^\{(?:\w|[^\x00-\x7F])+(\[.*\])?\}$", "s");
lre!(re_bt_name, r"^\{((?:\w|[^\x00-\x7F])+)", "");
lre!(re_bt_word, r"^\w{1,64}$", "");
lre!(re_fd_ws_end, r"^(?:[ \t]|\\\n)*$", "");

fn fd_variable_label(e: &str) -> String {
    let Some(c) = re_bt_name().captures(e) else { return "{\u{2026}}".to_string() };
    let t = c.get(1).unwrap().as_str().to_string();
    let n = if re_bt_word().is_match(&t) { t.clone() } else { "\u{2026}".to_string() };
    if e.chars().nth(t.chars().count() + 1) == Some('[') {
        format!("{{{n}[\u{2026}]}}")
    } else {
        format!("{{{n}}}")
    }
}

fn fd_variable_redirect(e: &Node, t: &[u8]) -> Option<String> {
    let n = if t.get(e.start) == Some(&123) { re_ss().captures(&e.text) } else { None };
    if let Some(n) = n {
        let mut r = e.end;
        let mut i = false;
        loop {
            let u = t.get(r).copied();
            if u == Some(32) || u == Some(9) {
                i = true;
                r += 1;
            } else if u == Some(92) && t.get(r + 1) == Some(&10) {
                r += 2;
            } else {
                break;
            }
        }
        let s = t.get(r).copied();
        let o = t.get(r + 1).copied();
        if (((s == Some(62) || s == Some(60)) && o != Some(40)) || (s == Some(38) && o == Some(62))) && !(i && n.get(1).is_some()) {
            return Some(e.text.clone());
        }
    }
    for r in &e.children {
        if let Some(i) = fd_variable_redirect(r, t) {
            return Some(i);
        }
    }
    None
}

const REDIRECT_OPS: [&str; 9] = [">", ">>", "<", ">&", "<&", ">|", "&>", "&>>", "<<<"];

fn file_redirect_shape(e: &Node) -> Option<Tc> {
    {
        let mut r = e.start;
        for s in &e.children {
            if s.start > r {
                let o = bytes_str(&e.text, r - e.start, s.start - e.start);
                if !re_fd_ws_end().is_match(&o) {
                    return Some(Tc::new("Redirect has unparsed bytes between children \u{2014} parser dropped content that shell will see"));
                }
            }
            r = s.end;
        }
        if r < e.end {
            let s = bytes_str(&e.text, r - e.start, e.text.len());
            if !re_fd_ws_end().is_match(&s) {
                return Some(Tc::new("Redirect has unparsed trailing bytes \u{2014} parser dropped content that shell will see"));
            }
        }
    }
    let mut t: Option<String> = None;
    let mut n = 0;
    for r in &e.children {
        if r.ty == "variable_name" {
            return Some(Tc::new(format!("Redirect uses {} fd-variable assignment \u{2014} modifies shell variable as side effect", r.text)));
        }
        if r.ty == "file_descriptor" {
            continue;
        }
        if r.ty == ">&-" || r.ty == "<&-" {
            t = Some(r.ty.clone());
            continue;
        }
        if REDIRECT_OPS.contains(&r.ty.as_str()) {
            t = Some(r.ty.clone());
            continue;
        }
        if matches!(t.as_deref(), Some(">&") | Some("<&")) && r.text.starts_with('-') {
            return Some(Tc::new("Redirect target after >& or <& starts with - \u{2014} bash treats the dash as close-fd and passes the rest to the command as a hidden argument"));
        }
        if matches!(t.as_deref(), Some(">&-") | Some("<&-")) {
            return Some(Tc::new("Close-fd redirect is followed by a word \u{2014} bash passes it to the command as a hidden argument"));
        }
        n += 1;
        t = None;
    }
    if n > 1 {
        return Some(Tc::new("Redirect has multiple targets \u{2014} post-redirect args swallowed"));
    }
    None
}

fn redirect_scan(e: &Node) -> Option<Tc> {
    if e.ty == "file_redirect" {
        if let Some(t) = file_redirect_shape(e) {
            return Some(t);
        }
    }
    if e.ty == "herestring_redirect" || e.ty == "heredoc_redirect" {
        for t in &e.children {
            if t.ty == "variable_name" {
                return Some(Tc::new(format!("Redirect uses {} fd-variable assignment \u{2014} modifies shell variable as side effect", fd_variable_label(&t.text))));
            }
        }
        if e.ty == "heredoc_redirect" {
            for t in &e.children {
                if !matches!(t.ty.as_str(), "heredoc_start" | "heredoc_body" | "<<" | "<<-" | "heredoc_end" | "file_descriptor") && !matches!(t.ty.as_str(), "file_redirect" | "pipeline") {
                    return Some(Tc::new("Text after the heredoc start on the same line cannot be statically analyzed"));
                }
            }
        }
    }
    for t in &e.children {
        if let Some(n) = redirect_scan(t) {
            return Some(n);
        }
    }
    None
}

fn parse_error_scan(e: &Node) -> Option<String> {
    if e.children.is_empty() {
        return if e.start == e.end && !e.ty.starts_with("heredoc_") { Some("Parse error".to_string()) } else { None };
    }
    for t in &e.children {
        if let Some(n) = parse_error_scan(t) {
            return Some(n);
        }
    }
    lre!(re_bracket_space, r"^\[[ \t]", "");
    if e.ty == "test_command" && e.children.first().map(|c| c.ty.as_str()) == Some("[") && !re_bracket_space().is_match(&e.text) {
        return Some("[ glued to the next word names another command".to_string());
    }
    None
}

lre!(re_pn, r"^\$[#^=~+]*[\w\u0080-\uffff]+$", "");
lre!(re_nonascii, r"[\u0080-\uffff]", "");
fn dollar_name_non_ascii(e: &str) -> bool {
    re_pn().is_match(e) && re_nonascii().is_match(e)
}

fn error_non_ascii(e: &Node) -> bool {
    if e.ty == "ERROR" && (e.text.starts_with("${") || dollar_name_non_ascii(&e.text)) {
        return true;
    }
    e.children.iter().any(|t| error_non_ascii(t))
}

lre!(re_dn_word, r"^[\w\u0080-\uffff]*$", "");
lre!(re_dn_head, r"^[\w\u0080-\uffff]*(?=\[|:[a-zA-Z&])", "");
fn hash_expansion_non_ascii(e: &Node) -> bool {
    let t = &e.children;
    for n in 0..t.len() {
        let r = &t[n];
        if r.ty == "simple_expansion" && r.children.iter().any(|i| i.ty == "special_variable_name" && i.text == "#") {
            let mut i = String::new();
            for o in n + 1..t.len() {
                let a = &t[o].text;
                i.push_str(a);
                if !re_dn_word().is_match(a) {
                    break;
                }
            }
            if let Some((s, en)) = re_dn_head().find_from(&i, 0) {
                if s == 0 && re_nonascii().is_match(&i[s..en]) {
                    return true;
                }
            }
        }
        if hash_expansion_non_ascii(r) {
            return true;
        }
    }
    false
}

fn has_comment(e: &Node) -> bool {
    e.children.iter().any(|t| t.ty == "comment" || has_comment(t))
}

fn blanks_between(e: &[u8], t: usize, n: usize) -> bool {
    let mut r = t;
    while r < n {
        let i = e.get(r).copied();
        if i == Some(32) || i == Some(9) {
            r += 1;
        } else if i == Some(92) && e.get(r + 1) == Some(&10) {
            r += 2;
        } else {
            return false;
        }
    }
    true
}

fn glued_paren_scan(e: &Node, t: &[u8], n: usize) -> Option<Tc> {
    for r in &e.children {
        let i = r.start as i64 - 1 - n as i64;
        if r.ty == "comment" && i >= 0 && matches!(t.get(i as usize), Some(41) | Some(40)) {
            return Some(Tc::new("comment glued to a paren \u{2014} bash reads `)#\u{2026}` and `(#\u{2026}` as a comment, but zsh reads a keyword- or word-glued `(\u{2026})` as a glob group whose `#\u{2026}` text is word content that executes").diff());
        }
        if let Some(s) = glued_paren_scan(r, t, n) {
            return Some(s);
        }
    }
    for r in &e.children {
        if r.ty == "case_item" && !r.children.iter().any(|i| i.ty == ")") && has_comment(r) {
            return Some(Tc::new("`case` pattern group holds a comment \u{2014} bash reads no comment inside a pattern list, but zsh reads the group as one glob word and expands its contents").diff());
        }
        if r.ty == "function" && !e.children.iter().any(|i| i.ty == "(") {
            let i = e.children.get(1);
            let s = e.children.iter().find(|a| a.ty == "redirected_statement").and_then(|a| a.children.first());
            let o = e.children.iter().find(|a| a.ty == "subshell").or(s.filter(|s| s.ty == "subshell"));
            if let (Some(i), Some(o)) = (i, o) {
                if blanks_between(t, i.end - n, o.start - n) {
                    return Some(Tc::new("`function` with a parenthesised body and no `()` \u{2014} bash reads a subshell body, but zsh reads one glob-group word and expands its contents").diff());
                }
            }
        }
        if matches!(r.ty.as_str(), "if" | "elif" | "else" | "while" | "until" | "case") && t.get(r.end - n) == Some(&40) {
            return Some(Tc::new(format!("`{}` glued to a paren \u{2014} bash reads a keyword and a subshell, but zsh reads one glob-group word and expands its contents", r.ty)).diff());
        }
    }
    None
}

lre!(re_qe_a, r"^[+-][^iEF]*$", "");
lre!(re_qe_b, r"[aA]", "");
fn array_flag(e: &str) -> bool {
    re_qe_a().is_match(e) && re_qe_b().is_match(e)
}

lre!(re_pv_flag, r"^-[pvV]+$", "");
lre!(re_v_in, r"[vV]", "");
lre!(re_alpha_flag, r"^-[a-zA-Z]+$", "");
lre!(re_lower_flag, r"^-[a-z]+$", "");
fn flag_has(e: &str, t: &str) -> bool {
    re_alpha_flag().is_match(e) && t.chars().any(|n| e.contains(n))
}
fn lower_flag_has(e: &str, t: &str) -> bool {
    re_lower_flag().is_match(e) && t.chars().any(|n| e.contains(n))
}
fn command_v_flag(e: &str) -> bool {
    re_pv_flag().is_match(e) && re_v_in().is_match(e)
}

lre!(re_gn_assigning, r"^[-+][rtx]+$", "");
lre!(re_gn_list_decl, r"^(?:-[fgprtxU]+|\+[grtx]+)$", "");
lre!(re_gn_list_local, r"^-[fprtx]+$", "");
lre!(re_gn_list_export, r"^-[aAfnp]+$", "");
lre!(re_gn_list_readonly, r"^-[aAfpx]+$", "");
lre!(re_gn_dash_r, r"^-.*r", "");
lre!(re_gn_strip, r"\+?=.*", "s");

fn declaration_options(e: &str, t: &[String]) -> Option<String> {
    let (assigning, listing): (Option<&Re>, Option<&Re>) = match e {
        "declare" | "typeset" => (Some(re_gn_assigning()), Some(re_gn_list_decl())),
        "local" => (Some(re_gn_assigning()), Some(re_gn_list_local())),
        "export" => (None, Some(re_gn_list_export())),
        "readonly" => (None, Some(re_gn_list_readonly())),
        _ => (None, None),
    };
    let mut r: HashSet<String> = HashSet::new();
    let mut i = e == "readonly";
    let mut s = false;
    let mut o: Option<String> = None;
    for a in t {
        if !re_flag_head().is_match(a) {
            if let Some(o) = &o {
                if a.contains('=') {
                    return Some(format!("{e} {o} with an assignment \u{2014} not every supported bash and zsh assigns under that option, so the value cannot be statically verified"));
                }
            }
            let u = re_gn_strip().replace_all(a, "");
            if i && a.contains('=') && r.contains(&u) {
                return Some(format!("{e} names '{}' twice \u{2014} the first makes it read-only, so bash does not carry out the second", display_placeholders(&u)));
            }
            r.insert(u);
            s = true;
        } else if s {
            return Some(format!("{e} word '{}' comes after the options \u{2014} the shell reads it as a name, which it cannot be, and bash and zsh go on from that error differently", display_placeholders(a)));
        } else if a == "--" {
            s = true;
        } else if assigning.is_some_and(|x| x.is_match(a)) {
            i = i || re_gn_dash_r().is_match(a);
        } else if listing.is_some_and(|x| x.is_match(a)) {
            if o.is_none() {
                o = Some(a.clone());
            }
        } else {
            return Some(format!("{e} option '{}' is not one bash and zsh are both known to accept \u{2014} a shell that rejects it assigns nothing, so the names it declares cannot be statically verified", display_placeholders(a)));
        }
    }
    None
}

fn declaration_context(e: &str, t: &[String]) -> Option<String> {
    let n: Vec<&String> = t.iter().filter(|r| !re_flag_head().is_match(r)).collect();
    if e == "local" && n.iter().any(|r| r.contains('=')) {
        return Some("'local' outside a function \u{2014} bash refuses that and assigns nothing, so the value cannot be statically verified".to_string());
    }
    if (e == "export" || e == "readonly") && !n.is_empty() && t.iter().any(|x| array_flag(x)) {
        return Some(format!("'{e}' gives a name the array attribute \u{2014} zsh empties a value it held and bash keeps it, so it cannot be statically verified"));
    }
    None
}

const STATEMENT_TYPES: [&str; 18] = [
    "command", "variable_assignment", "variable_assignments", "list", "pipeline", "redirected_statement", "negated_command", "declaration_command", "unset_command",
    "test_command", "subshell", "compound_statement", "if_statement", "while_statement", "for_statement", "case_statement", "function_definition", "ERROR",
];
fn container_type(t: &str) -> bool {
    matches!(t, "program" | "list" | "pipeline" | "redirected_statement")
}

fn same_line(e: &Node, t: &[u8], n: &Node, r: &Node) -> bool {
    let a = n.end - e.start;
    let b = r.start - e.start;
    let s = if a <= b && b <= t.len() { String::from_utf8_lossy(&t[a..b]).into_owned() } else { String::new() };
    lre!(re_crlf_nl, r"\\\r?\n", "");
    !re_crlf_nl().replace_all(&s, "").contains('\n')
}

fn same_line_statements(e: &Node) -> Option<Tc> {
    let mut t: Option<&N> = None;
    let mut n: Option<Vec<u8>> = None;
    for r in &e.children {
        if STATEMENT_TYPES.contains(&r.ty.as_str()) {
            if let Some(tt) = t {
                let mut s = r;
                while container_type(&s.ty) {
                    let Some(o) = s.children.first() else { break };
                    s = o;
                }
                if matches!(s.ty.as_str(), "negated_command" | "if_statement" | "while_statement" | "for_statement" | "subshell") {
                    let bytes = n.get_or_insert_with(|| e.text.as_bytes().to_vec());
                    if same_line(e, bytes, tt, s) {
                        let reason = if s.ty == "subshell" {
                            "`(\u{2026})` group directly follows a statement or word on the same line \u{2014} bash rejects the line, but zsh reads the glued `(\u{2026})` as a glob-group word and expands what follows it"
                        } else {
                            "statement directly follows another statement on the same line \u{2014} bash reads the text as one command (`!` and shell keywords are plain words after an assignment), not two statements"
                        };
                        return Some(Tc::new(reason).diff());
                    }
                }
            }
            t = Some(r);
        } else {
            t = None;
        }
        if let Some(i) = same_line_statements(r) {
            return Some(i);
        }
    }
    None
}

const STATEMENT_KINDS: [&str; 6] = ["command", "pipeline", "list", "negated_command", "declaration_command", "unset_command"];
const LIST_SEPARATORS: [&str; 7] = ["&&", "||", "|", ";", "&", "|&", "\n"];
const REDIRECT_NODES: [&str; 3] = ["file_redirect", "herestring_redirect", "heredoc_redirect"];
const RAW_QUOTED: [&str; 3] = ["raw_string", "string", "arithmetic_expansion"];

lre!(re_me_cond, r"^[+-].*m", "");
lre!(re_flag_f2, r"^[+-].*f", "");
lre!(re_flag_uu, r"^[+-].*[uU]", "");
lre!(re_flag_iluefr, r"^[+-].*[iluEFLRZ]", "");
lre!(re_flag_t, r"^[+-].*T", "");
lre!(re_pre_eq_bracket, r"^[^=]*\[", "");
lre!(re_name_plus, r"^[A-Za-z_][A-Za-z0-9_]*\+?$", "");
lre!(re_dash_f_flag, r"^-[A-Za-z]*[fF]", "");

#[derive(Clone, Debug, Default)]
pub struct Assign {
    pub name: String,
    pub value: String,
    pub is_append: bool,
}

pub struct An {
    plain_unquoted_heredocs: bool,
    divergent: bool,
    uncertain_write: bool,
    budget: i64,
    decl_prefix: Option<Vec<bool>>,
    decl_count: usize,
    tracked_vals: OMap,
    k_flag: bool,
    assigned_names: HashSet<String>,
    decl_exports: Option<Vec<bool>>,
    uses_assigned: bool,
    for_word_network: bool,
    bg_op: bool,
    reads_unset_pid: bool,
    unset_pid_empty: bool,
    xe: i64,
    later_pass: bool,
    loop_node: Option<*const Node>,
    loop_depth: usize,
    m_count: i64,
    le_count: i64,
    g_count: i64,
}

impl An {
    fn new(plain_unquoted_heredocs: bool, divergent: bool, decl_prefix: Option<Vec<bool>>, unset_pid_empty: bool, later: bool, text_len: usize) -> An {
        An {
            plain_unquoted_heredocs,
            divergent,
            uncertain_write: false,
            budget: (text_len * 16) as i64,
            decl_prefix,
            decl_count: 0,
            tracked_vals: OMap::default(),
            k_flag: false,
            assigned_names: HashSet::new(),
            decl_exports: None,
            uses_assigned: false,
            for_word_network: false,
            bg_op: false,
            reads_unset_pid: false,
            unset_pid_empty,
            xe: 0,
            later_pass: later,
            loop_node: None,
            loop_depth: 0,
            m_count: 0,
            le_count: 0,
            g_count: 0,
        }
    }

    fn ee(&self, reason: impl Into<String>) -> Option<Tc> {
        if self.divergent { None } else { Some(Tc::new(reason).divergent()) }
    }

    fn taint(e: &mut OMap, t: &str) {
        if e.get(t).is_some_and(|v| v.contains(UNCERTAIN)) {
            return;
        }
        e.set(t, TRACKED.to_string());
    }

    fn re_prefix() -> String {
        format!("{UNCERTAIN}\0")
    }

    fn ke(&self, e: &str) -> String {
        if self.divergent && e.starts_with(&An::re_prefix()) { e[An::re_prefix().len()..].to_string() } else { e.to_string() }
    }

    fn ut(&self, e: Option<&String>, t: &str, n: &str) -> Option<Tc> {
        let e = e?;
        if !has_placeholder(&self.ke(e)) {
            return None;
        }
        if !self.divergent && e.contains(UNCERTAIN) {
            Some(Tc::new(t).node(n).divergent())
        } else {
            Some(Tc::new(t).node(n))
        }
    }

    fn ft(&mut self, e: &mut OMap, t: &str, n: bool) {
        self.assigned_names.insert(t.to_string());
        if n && self.divergent {
            self.uncertain_write = true;
        }
        let v = if !n { String::new() } else if self.divergent { An::re_prefix() } else { UNCERTAIN.to_string() };
        e.set(t, v);
    }

    fn merge_conditional(&mut self, e: &mut OMap, t: &OMap) {
        for (n, r) in e.entries() {
            if t.get(&n) != Some(&r) {
                if !self.divergent && self.tracked_vals.get(&n) == Some(&r) {
                    self.k_flag = true;
                }
                self.uncertain_write = self.uncertain_write || self.divergent;
                let nv = if !self.divergent {
                    UNCERTAIN.to_string()
                } else if r.contains(UNCERTAIN) {
                    r.clone()
                } else {
                    format!("{}{}", An::re_prefix(), r)
                };
                e.set(&n, nv);
            }
        }
        for n in t.keys() {
            if !e.has(&n) {
                e.set(&n, UNCERTAIN.to_string());
            }
        }
    }

    fn re(&mut self, e: &mut OMap, t: &OMap) {
        for (n, r) in t.entries() {
            if let Some(i) = e.get(&n).cloned() {
                if i != r {
                    let s = self.ke(&r);
                    if self.tracked_vals.get(&n) == Some(&s) && self.ke(&i) != s {
                        self.k_flag = true;
                    }
                    An::taint(e, &n);
                }
            }
        }
        for n in e.keys() {
            if !t.has(&n) {
                An::taint(e, &n);
            }
        }
    }

    fn rt(&mut self, e: &mut OMap, t: &Assign, n: bool) {
        if self.unset_pid_empty && t.value.is_empty() && !t.is_append {
            e.set(&t.name, String::new());
            return;
        }
        if n {
            An::taint(e, &t.name);
            return;
        }
        if t.is_append && !e.has(&t.name) {
            return;
        }
        let r = e.get(&t.name).cloned();
        if let Some(r) = &r {
            if r != &t.value && !t.is_append && !has_placeholder(&t.value) {
                An::taint(e, &t.name);
                return;
            }
        }
        let i = if t.is_append { format!("{}{}", r.unwrap_or_default(), t.value) } else { t.value.clone() };
        e.set(&t.name, i);
    }

    fn oe(&self, e: &str) -> Option<Tc> {
        self.ee(format!("'{e}' is set for one command that carries an expansion which can fail at runtime \u{2014} whether the assignment stands for later commands cannot be statically verified"))
    }

    fn spend(&mut self, len: usize) -> bool {
        if len as i64 > self.budget {
            return false;
        }
        self.budget -= len as i64;
        true
    }
}

fn push_true(t: &mut Vec<Cmd>, e: &Node) {
    t.push(Cmd { argv: vec!["true".into()], text: e.text.clone(), has_unquoted_glob: has_unquoted_glob(&e.text), ..Default::default() });
}

fn has_arithmetic(e: &Node) -> bool {
    e.ty == "arithmetic_expansion" || e.children.iter().any(|t| has_arithmetic(t))
}

pub fn node_tc(e: &Node) -> Tc {
    if e.ty == "ERROR" {
        let reason = if dollar_name_non_ascii(&e.text) || (e.text.starts_with("${") && dollar_non_ascii(&e.text)) {
            "A $ followed by non-ASCII text in this command can't be checked before it runs"
        } else {
            "Parse error"
        };
        return Tc::new(reason).node(e.ty.clone());
    }
    Tc::new(too_complex_text(node_label(&e.ty))).node(e.ty.clone())
}

pub fn too_complex_text(e: Option<&str>) -> String {
    match e {
        None => "This command can't be checked before it runs".to_string(),
        Some(e) => format!("{e} in this command can't be checked before it runs"),
    }
}

fn node_label(ty: &str) -> Option<&'static str> {
    Some(match ty {
        "simple_expansion" => "A variable",
        "expansion" => "A variable in braces",
        "command_substitution" => "A nested command",
        "process_substitution" => "A command used as a file",
        "brace_expression" => "A brace pattern",
        "ansi_c_string" => "Text with escape codes",
        "translated_string" => "Translatable text",
        "test_command" => "A test in brackets",
        "herestring_redirect" => "A here-string",
        "heredoc_redirect" => "A here-document",
        "subshell" => "A group in parentheses",
        "compound_statement" => "A group in braces or double parentheses",
        "for_statement" => "A for or select loop",
        "c_style_for_statement" => "A counting for loop",
        "while_statement" => "A while or until loop",
        "until_statement" => "An until loop",
        "if_statement" => "An if statement",
        "case_statement" => "A case statement",
        "function_definition" => "A function definition",
        "array" => "A list of values",
        "string" => "Quoted text",
        "file_redirect" => "A file redirect",
        "pipeline" => "A pipeline",
        "concatenation" => "Joined pieces of text",
        "variable_assignment" => "A variable assignment",
        "variable_assignments" => "Variable assignments",
        _ => return None,
    })
}

impl An {
    fn trailing_other(e: &Node) -> Option<N> {
        let mut t: Option<&N> = None;
        for n in &e.children {
            if n.ty == "!" || n.ty == "comment" || LIST_SEPARATORS.contains(&n.ty.as_str()) {
                continue;
            }
            t = Some(n);
        }
        let t = t?;
        if t.ty == "list" || t.ty == "negated_command" {
            return An::trailing_other(t);
        }
        if !STATEMENT_KINDS.contains(&t.ty.as_str()) && !matches!(t.ty.as_str(), "test_command" | "redirected_statement") {
            return Some(t.clone());
        }
        None
    }

    pub fn i(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>, i: bool, s: bool) -> Res<()> {
        let _ = i;
        if e.ty == "command" {
            let o = self.ms(e, t, n, r)?;
            let mut o = o;
            if s {
                o.and_chain_operand = true;
            }
            t.push(o);
            return Ok(());
        }
        if e.ty == "redirected_statement" {
            return self.rs(e, t, n, r, i, s);
        }
        if e.ty == "comment" {
            return Ok(());
        }
        if container_type(&e.ty) {
            let o = e.ty == "pipeline";
            let a = t.len();
            let mut u = false;
            if !o {
                for f in &e.children {
                    if f.ty == "||" || f.ty == "&" {
                        u = true;
                        break;
                    }
                }
            }
            let d: Option<OMap> = if u { Some(n.clone()) } else { None };
            let mut m: Option<OMap> = if o { Some(n.clone()) } else { None };
            let mut y: Option<Vec<String>> = None;
            let h = s && (if e.ty == "program" { e.children.iter().filter(|f| f.ty != "comment").count() == 1 } else { e.ty == "list" && !e.children.iter().any(|f| LIST_SEPARATORS.contains(&f.ty.as_str()) && f.ty != "&&") });
            for f in &e.children {
                if LIST_SEPARATORS.contains(&f.ty.as_str()) {
                    self.bg_op = self.bg_op || f.ty == "&";
                    if matches!(f.ty.as_str(), "||" | "|" | "|&" | "&") {
                        if f.ty == "||" {
                            let ys = y.get_or_insert_with(Vec::new);
                            if self.loop_depth == 0 {
                                for p in n.keys() {
                                    if !ys.contains(&p) {
                                        ys.push(p);
                                    }
                                }
                            }
                            let x = d.clone().unwrap_or_else(|| n.clone());
                            let mut nm = x.clone();
                            for (p, g) in n.entries() {
                                if x.get(&p) != Some(&g) {
                                    An::taint(&mut nm, &p);
                                }
                            }
                            for p in x.keys() {
                                if !n.has(&p) {
                                    An::taint(&mut nm, &p);
                                }
                            }
                            m = Some(nm);
                        } else {
                            m = Some(d.clone().unwrap_or_else(|| n.clone()));
                        }
                    } else if let Some(ys) = y.take() {
                        for x in ys {
                            An::taint(n, &x);
                        }
                        m = None;
                    }
                    continue;
                }
                let is_prog = e.ty == "program";
                match m.as_mut() {
                    Some(mm) => self.i(f, t, mm, r, is_prog, h)?,
                    None => self.i(f, t, n, r, is_prog, h)?,
                }
                if y.is_some() && self.loop_depth > 0 {
                    if let Some(mm) = &m {
                        let mm = mm.clone();
                        self.re(n, &mm);
                    }
                }
            }
            if let Some(ys) = y {
                for f in ys {
                    An::taint(n, &f);
                }
            }
            if o {
                if let Some(mm) = &m {
                    let mm = mm.clone();
                    self.re(n, &mm);
                }
                if t.len() == a {
                    push_true(t, e);
                }
            }
            return Ok(());
        }
        if e.ty == "negated_command" {
            let o = t.len();
            for a in &e.children {
                if a.ty == "!" {
                    continue;
                }
                self.i(a, t, n, r, false, false)?;
            }
            if t.len() == o {
                push_true(t, e);
            }
            return Ok(());
        }
        if e.ty == "declaration_command" {
            return self.declaration_command(e, t, n, r);
        }
        if e.ty == "variable_assignment" {
            let o = t.len();
            let a = self.mt(e, t, n, r)?;
            if user_influence_name(&a.name) {
                return Err(Tc::new(format!("{} assignment alters command lookup/execution for subsequent commands", a.name)).node("variable_assignment"));
            }
            if integer_attr_unsafe(&a.name, &a.value) {
                return Err(Tc::new(format!("{} has integer attribute \u{2014} assignment arith-evals RHS, which can execute subscript command substitution or abort/diverge at runtime", a.name)).node("variable_assignment"));
            }
            self.rt(n, &a, o > 0);
            r.push(a.name.clone());
            if t.len() == o && (has_arithmetic(e) || READONLY_SPECIAL.contains(&a.name.as_str())) {
                push_true(t, e);
            }
            return Ok(());
        }
        if e.ty == "for_statement" {
            return self.for_statement(e, t, n, r);
        }
        if e.ty == "if_statement" || e.ty == "while_statement" {
            return self.if_while(e, t, n, r);
        }
        if e.ty == "subshell" {
            let mut o = n.clone();
            let a = t.len();
            let mut u = false;
            for d in &e.children {
                if d.ty == "(" || d.ty == ")" {
                    continue;
                }
                if d.ty != "comment" {
                    u = true;
                }
                self.i(d, t, &mut o, r, false, false)?;
            }
            if u && t.len() == a {
                push_true(t, e);
            }
            return Ok(());
        }
        if e.ty == "test_command" {
            let o = e.children.iter().any(|m| m.ty == "[[");
            if let Some(a) = test_command_gaps(e, o) {
                return Err(a);
            }
            let mut u: Vec<String> = vec!["[[".into()];
            let d = self.g_count;
            for m in &e.children {
                if matches!(m.ty.as_str(), "[[" | "]]" | "[" | "]") {
                    continue;
                }
                self.test_operand(m, &mut u, t, n, r, o)?;
            }
            t.push(Cmd { argv: u, text: e.text.clone(), has_unquoted_glob: has_unquoted_glob(&e.text), carve_out_may_desync_quote_scan: self.g_count != d, ..Default::default() });
            return Ok(());
        }
        if e.ty == "unset_command" {
            return self.unset_command(e, t, n);
        }
        Err(node_tc(e))
    }
}

lre!(re_assigned_ro_name, r"^[A-Za-z_][A-Za-z0-9_]*$", "");

const READONLY_SPECIAL: [&str; 13] = ["BASHOPTS", "BASH_VERSINFO", "EUID", "PPID", "SHELLOPTS", "UID", "FUNCNAME", "GROUPS", "BASH_ARGC", "BASH_ARGV", "BASH_LINENO", "BASH_SOURCE", "BASHPID"];

fn in_set(set: &[&str], x: &str) -> bool {
    set.contains(&x)
}

const NO_ASSIGN_VARS: [&str; 20] = ["HOME", "PWD", "OLDPWD", "USER", "LOGNAME", "SHELL", "PATH", "HOSTNAME", "UID", "EUID", "PPID", "RANDOM", "SECONDS", "LINENO", "TMPDIR", "BASH_VERSION", "BASHPID", "SHLVL", "HISTFILE", "IFS"];

const SPECIAL_DYNAMIC: [&str; 55] = [
    "_", "RANDOM", "SECONDS", "LINENO", "BASH_COMMAND", "FUNCNAME", "EPOCHSECONDS", "EPOCHREALTIME", "SRANDOM", "BASHPID", "BASH_MONOSECONDS", "BASH_TRAPSIG", "HISTCMD", "ERRNO", "REPLY", "reply",
    "PIPESTATUS", "pipestatus", "BASH_SOURCE", "DIRSTACK", "GROUPS", "BASH_ARGV", "BASH_ARGC", "BASH_SUBSHELL", "BASH_LINENO", "BASH_ARGV0", "BASH_REMATCH", "MATCH", "match", "MBEGIN", "MEND", "mbegin",
    "mend", "OPTARG", "OPTIND", "argv", "FIGNORE", "fignore", "PSVAR", "psvar", "WATCH", "watch", "HISTCHARS", "histchars", "PS1", "PROMPT", "prompt", "PS2", "PROMPT2", "PS3", "PROMPT3", "PS4", "PROMPT4", "RPS1", "RPROMPT",
];

fn special_dynamic(x: &str) -> bool {
    SPECIAL_DYNAMIC.contains(&x) || x == "RPS2" || x == "RPROMPT2"
}

const INT_ATTR: [&str; 44] = [
    "RANDOM", "SECONDS", "LINENO", "OPTIND", "MAILCHECK", "HISTCMD", "SRANDOM", "EPOCHSECONDS", "EPOCHREALTIME", "BASHPID", "BASH_MONOSECONDS", "BASH_TRAPSIG", "COLUMNS", "LINES", "SHLVL", "ERRNO", "TMOUT", "HISTSIZE",
    "SAVEHIST", "TRY_BLOCK_ERROR", "TRY_BLOCK_INTERRUPT", "KEYTIMEOUT", "LISTMAX", "LOGCHECK", "PERIOD", "FUNCNEST", "UID", "EUID", "GID", "EGID", "REPORTTIME", "REPORTMEMORY", "DIRSTACKSIZE", "BAUD",
    "ZLE_RPROMPT_INDENT", "MBEGIN", "MEND", "PPID", "ARGC", "ZSH_SUBSHELL", "TTYIDLE", "status", "", "",
];

lre!(re_int_ok, r"^(0|[1-9][0-9]{0,17})$", "");
fn integer_attr_unsafe(e: &str, t: &str) -> bool {
    if e.is_empty() || !INT_ATTR.contains(&e) {
        return false;
    }
    lre!(re_cmd_sub, r"\$\(", "");
    if t.contains('[') || t.contains('`') || re_cmd_sub().is_match(t) || has_placeholder(t) {
        return true;
    }
    !re_int_ok().is_match(t)
}

const COMMAND_LOOKUP_NAMES: [&str; 40] = [
    "path", "home", "dirstack", "tmpprefix", "bash_env", "env", "cdpath", "globignore", "shell", "fpath", "bash_loadables_path", "module_path", "manpath", "mailpath", "readnullcmd", "nullcmd", "histfile", "zdotdir",
    "functions", "commands", "aliases", "galiases", "saliases", "bash_cmds", "bash_aliases", "execignore", "bash_source_path", "lang", "language", "lc_all", "lc_ctype", "lc_collate", "lc_messages", "lc_numeric",
    "lc_time", "histchars", "textdomain", "textdomaindir", "", "",
];
pub fn influences_execution(e: &str) -> bool {
    let t = e.to_lowercase();
    (!t.is_empty() && COMMAND_LOOKUP_NAMES.contains(&t.as_str())) || t.starts_with("ld_") || t.starts_with("dyld_") || t.starts_with("bash_func_")
}
fn user_influence_name(e: &str) -> bool {
    influences_execution(e)
}
pub fn writes_unsafe(e: &str) -> bool {
    influences_execution(e) || e == "IFS" || e == "PS4" || e == "PROMPT4" || (!e.is_empty() && INT_ATTR.contains(&e))
}

fn test_gap_ok(e: &str, t: bool) -> bool {
    let c: Vec<char> = e.chars().collect();
    let mut n = 0;
    while n < c.len() {
        let r = c[n];
        if r == ' ' || r == '\t' {
            n += 1;
            continue;
        }
        if r == '\\' && c.get(n + 1) == Some(&'\n') {
            n += 2;
            continue;
        }
        if t && r == '\n' {
            n += 1;
            continue;
        }
        if t && r == '#' {
            n += 1;
            while n < c.len() && c[n] != '\n' {
                n += 1;
            }
            continue;
        }
        return false;
    }
    true
}

fn test_command_gaps(e: &Node, t: bool) -> Option<Tc> {
    let mut r = e.start;
    for i in &e.children {
        if i.start > r {
            let s = bytes_str(&e.text, r - e.start, i.start - e.start);
            if !test_gap_ok(&s, t) {
                return Some(Tc::new("Test command has unparsed bytes between children \u{2014} parser dropped content that shell will see"));
            }
        }
        r = r.max(i.end);
        if matches!(i.ty.as_str(), "unary_expression" | "binary_expression" | "negated_expression" | "parenthesized_expression") {
            if let Some(s) = test_command_gaps(i, t) {
                return Some(s);
            }
        }
    }
    if r < e.end {
        let i = bytes_str(&e.text, r - e.start, e.text.len());
        if !test_gap_ok(&i, t) {
            return Some(Tc::new("Test command has unparsed bytes after its last child \u{2014} parser dropped content that shell will see"));
        }
    }
    None
}

lre!(re_decl_assign_name, r"^[A-Za-z_][A-Za-z0-9_]*\+?$", "");
lre!(re_dash_any_f, r"^[+-].*f", "");
lre!(re_dash_any_u, r"^[+-].*[uU]", "");

impl An {
    fn decl_assign_check(&self, a: bool, o: usize, n: &OMap, g: &str, r: &str) -> Option<Tc> {
        if !a {
            return None;
        }
        let existing = n.get(g);
        let b = o == 0 && !has_placeholder(r);
        let w = existing.is_some_and(|x| !has_placeholder(x));
        if b || w {
            self.ee(format!("'{g}' is assigned by a declaration carrying an expansion that can fail at runtime, which assigns nothing when it fails \u{2014} its value cannot be statically verified"))
        } else {
            None
        }
    }

    fn declaration_command(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>) -> Res<()> {
        let o = t.len();
        let a = e.children.iter().any(|g| has_arithmetic(g));
        let d = self.g_count;
        let mut m = n.clone();
        let mut y = false;
        let mut h = false;
        let mut f = false;
        let mut c: Vec<String> = Vec::new();
        let mut x: i64 = -1;
        for g in &e.children {
            let adjacent = g.start as i64 == x;
            x = g.end as i64;
            let head = c.first().cloned();
            let hd = head.as_deref().unwrap_or("");
            match g.ty.as_str() {
                "export" | "local" | "readonly" | "declare" | "typeset" => c.push(g.text.clone()),
                "word" | "number" | "raw_string" | "string" | "concatenation" => {
                    if adjacent {
                        return Err(Tc::new(format!("{} operand is split across adjacent quoted segments \u{2014} the shell joins them into one word the analyzer cannot verify", head.clone().unwrap_or_else(|| "declaration".into()))).diff());
                    }
                    let w = self.b(g, t, &mut m, r)?;
                    if re_me_cond().is_match(&w) {
                        return Err(Tc::new(format!("{hd} flag {w} \u{2014} zsh -m/+m pattern-assigns every matching variable; cannot statically model target set")).node("declaration_command"));
                    }
                    if matches!(hd, "declare" | "typeset" | "local" | "readonly") {
                        if re_dash_any_f().is_match(&w) {
                            y = true;
                        }
                        if re_dash_any_u().is_match(&w) {
                            h = true;
                        }
                        if y && h {
                            return Err(Tc::new(format!("{hd} with both -f and -u/-U flags \u{2014} zsh marks a function for autoload (synonym of 'autoload'), creating a function from file contents at call time")).node("declaration_command"));
                        }
                    }
                    if matches!(hd, "declare" | "typeset" | "local") && re_t_flag().is_match(&w) {
                        let mut tc = Tc::new(format!("declare flag {w} changes assignment semantics (nameref/integer/float/array/width-truncation/case-conversion)"));
                        if operands_plain(e) {
                            tc = tc.node("declaration_command");
                        } else {
                            tc = tc.diff();
                        }
                        return Err(tc);
                    }
                    if (hd == "export" || hd == "readonly") && array_flag(&w) && !operands_plain(e) {
                        return Err(Tc::new(format!("{hd} flag {w} with an operand bash would evaluate as a compound array assignment")).diff());
                    }
                    if (hd == "export" || hd == "readonly") && re_flag_iluefr().is_match(&w) {
                        let mut tc = Tc::new(format!("{hd} flag {w} \u{2014} zsh bin_typeset mathevals (-i/-E/-F), width-truncates (-L/-R/-Z), or case-converts (-l/-u) the assigned value"));
                        if operands_plain(e) {
                            tc = tc.node("declaration_command");
                        } else {
                            tc = tc.diff();
                        }
                        return Err(tc);
                    }
                    if re_flag_t().is_match(&w) {
                        return Err(Tc::new(format!("{hd} -T creates a user-defined zsh tied pair \u{2014} tracked literals for its operands are unreliable")).node("declaration_command"));
                    }
                    if matches!(hd, "declare" | "typeset" | "local" | "export") && !w.starts_with('-') && re_pre_eq_bracket().is_match(&w) {
                        return Err(Tc::new(format!("{hd} positional '{w}' contains array subscript \u{2014} zsh/bash evaluate $(cmd) in subscripts")).diff());
                    }
                    if matches!(hd, "declare" | "typeset" | "local") && !re_flag_head().is_match(&w) && !plain_name_operand(g, c.iter().any(|b| re_flag_f().is_match(b))) {
                        return Err(Tc::new(format!("{hd} operand '{}' is not a plain NAME with an inert value \u{2014} the shell may re-parse it as a subscript, an expanded name or a compound assignment", g.text)).diff());
                    }
                    if !w.starts_with('-') {
                        if let Some(b) = w.find('=') {
                            if b > 0 {
                                let wn = &w[..b];
                                if re_decl_assign_name().is_match(wn) {
                                    let k = wn.ends_with('+');
                                    f = f || k;
                                    let p = if k { &wn[..wn.len() - 1] } else { wn };
                                    if let Some(v) = self.decl_assign_check(a, o, n, p, &w[b + 1..]) {
                                        return Err(v);
                                    }
                                    let asg = Assign { name: p.to_string(), value: w[b + 1..].to_string(), is_append: k };
                                    self.rt(n, &asg, o > 0);
                                    r.push(p.to_string());
                                }
                            }
                        }
                    }
                    c.push(w);
                }
                "variable_assignment" => {
                    if matches!(hd, "declare" | "typeset" | "local") && !plain_name_operand(g, c.iter().any(|w| re_flag_f().is_match(w))) {
                        return Err(Tc::new(format!("{hd} operand '{}' is not a plain NAME with an inert value \u{2014} the shell may re-parse it as a subscript, an expanded name or a compound assignment", g.text)).diff());
                    }
                    let asg = self.mt(g, t, &mut m, r)?;
                    if let Some(b) = self.decl_assign_check(a, o, n, &asg.name, &asg.value) {
                        return Err(b);
                    }
                    self.rt(n, &asg, o > 0);
                    f = f || asg.is_append;
                    r.push(asg.name.clone());
                    c.push(format!("{}={}", asg.name, asg.value));
                }
                "variable_name" => {
                    let w = g.text.clone();
                    if matches!(hd, "declare" | "typeset" | "local" | "export") && !w.starts_with('-') && re_pre_eq_bracket().is_match(&w) {
                        return Err(Tc::new(format!("{hd} positional '{w}' contains array subscript \u{2014} backslash-escaped form de-escapes to [$(cmd)] at runtime")).diff());
                    }
                    let b = c.iter().any(|w| re_dash_f_flag().is_match(w));
                    if !re_name().is_match(&w) && !(b && re_name_f().is_match(&w)) {
                        return Err(Tc::new(format!("{hd} operand '{w}' is not a plain variable name \u{2014} the shell may turn it into an assignment the parser did not see")).diff());
                    }
                    c.push(w);
                }
                "ansi_c_string" => {
                    return Err(Tc::new(format!("{} operand {} \u{2014} a $'\u{2026}' word the shell decodes, which may carry a subscript the parser cannot read", head.clone().unwrap_or_else(|| "declaration".into()), g.text)).diff());
                }
                _ => return Err(node_tc(g)),
            }
        }
        let first = c.first().cloned().unwrap_or_default();
        let rest: Vec<String> = c.iter().skip(1).cloned().collect();
        if let Some(p) = declaration_options(&first, &rest) {
            if !self.divergent {
                let mut tc = Tc::new(p).divergent();
                if operands_plain(e) {
                    tc = tc.node("declaration_command");
                }
                return Err(tc);
            }
        }
        t.push(Cmd {
            argv: c,
            text: e.text.clone(),
            has_unquoted_glob: has_unquoted_glob(&e.text),
            carve_out_may_desync_quote_scan: self.g_count != d,
            operand_appends: f,
            ..Default::default()
        });
        Ok(())
    }
}

fn vf_env_scrub() -> bool {
    false
}

impl An {
    fn loop_unmodelled(e: &Node) -> bool {
        matches!(e.ty.as_str(), "for_statement" | "while_statement") && vf_env_scrub()
    }

    fn glob_for_flag() -> bool {
        true
    }

    fn for_statement(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>) -> Res<()> {
        if An::loop_unmodelled(e) {
            return Err(node_tc(e));
        }
        let o = self.en(e, t, n, r)?;
        let mut a: Option<String> = None;
        let mut u: Option<N> = None;
        let d = t.len();
        let mut m = false;
        for f in &e.children {
            if f.ty == "variable_name" {
                a = Some(f.text.clone());
            } else if f.ty == "do_group" {
                u = Some(f.clone());
            } else if f.ty == "select" {
                return Err(Tc::new("select statement reads stdin into $REPLY; cannot statically model").node("for_statement"));
            } else if matches!(f.ty.as_str(), "for" | "in" | ";") {
                continue;
            } else if f.ty == "command_substitution" {
                self.kt(f, t, n, r)?;
                self.for_word_network = self.for_word_network || windows_special_path(CMDSUB);
            } else {
                let c = self.b(f, t, n, r)?;
                self.for_word_network = self.for_word_network || (!RAW_QUOTED.contains(&f.ty.as_str()) && windows_special_path(&c));
                if has_arithmetic(f) {
                    m = true;
                } else if (has_unquoted_glob(&f.text) || word_may_glob(f)) && An::glob_for_flag() {
                    m = true;
                }
            }
        }
        let (Some(a), Some(u)) = (a, u) else { return Err(node_tc(e)) };
        if a == "PS4" || a == "IFS" || in_set(&READONLY_SPECIAL, &a) || a == "BASH_ARGV0" || influences_execution(&a) || INT_ATTR.contains(&a.as_str()) || NO_ASSIGN_VARS.contains(&a.as_str()) || special_dynamic(&a) {
            return Err(Tc::new(format!("{a} as loop variable bypasses assignment validation")).node("for_statement"));
        }
        if let Some(y) = n.get(&a) {
            if !has_placeholder(y) {
                let shown: String = y.chars().take(40).collect();
                return Err(Tc::new(format!("for-loop variable '{a}' would overwrite tracked literal {}; post-loop value cannot be statically determined", json_string(&shown))).node("for_statement"));
            }
        }
        n.delete(&a);
        r.push(a.clone());
        let mut h = n.clone();
        self.pe(&u, &mut h);
        for f in &o {
            An::taint(&mut h, f);
        }
        h.delete(&a);
        for f in &u.children {
            if matches!(f.ty.as_str(), "do" | "done" | ";") {
                continue;
            }
            self.i(f, t, &mut h, r, false, false)?;
        }
        self.re(n, &h);
        if m && t.len() == d {
            push_true(t, e);
        }
        Ok(())
    }

    fn if_while(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>) -> Res<()> {
        if An::loop_unmodelled(e) {
            return Err(node_tc(e));
        }
        let mut o: Option<HashSet<String>> = None;
        let mut a: Option<OMap> = None;
        if e.ty == "while_statement" {
            let d = self.en(e, t, n, r)?;
            o = Some(n.keys().into_iter().collect());
            a = Some(n.clone());
            self.pe(e, n);
            for m in d {
                An::taint(n, &m);
                if let Some(aa) = a.as_mut() {
                    An::taint(aa, &m);
                }
            }
        }
        let mut u = false;
        for d in &e.children {
            if matches!(d.ty.as_str(), "if" | "fi" | "else" | "elif" | "while" | "until" | ";") {
                continue;
            }
            if d.ty == "then" {
                u = true;
                continue;
            }
            if d.ty == "do_group" {
                let mut f = n.clone();
                self.pe(d, &mut f);
                for c in &d.children {
                    if matches!(c.ty.as_str(), "do" | "done" | ";") {
                        continue;
                    }
                    self.i(c, t, &mut f, r, false, false)?;
                }
                self.re(n, &f);
                continue;
            }
            if d.ty == "elif_clause" || d.ty == "else_clause" {
                let mut f = n.clone();
                for c in &d.children {
                    if matches!(c.ty.as_str(), "elif" | "else" | "then" | ";") {
                        continue;
                    }
                    self.i(c, t, &mut f, r, false, false)?;
                }
                self.re(n, &f);
                continue;
            }
            let mut m = n.clone();
            let y = t.len();
            self.i(d, t, &mut m, r, false, false)?;
            if !u {
                for (f, c) in m.entries() {
                    let x = a.as_ref().unwrap_or(n).get(&f).cloned();
                    if let Some(x) = &x {
                        if !has_placeholder(x) && &c != x {
                            return Err(Tc::new(format!("'{f}' was tracked as literal '{x}' but condition may modify it (||/pipeline/unset/&&-short-circuit) \u{2014} cannot prove downstream value")).node(e.ty.clone()));
                        }
                    }
                    if x.as_ref().is_some_and(|x| x.contains(UNCERTAIN)) && Some(&c) != x.as_ref() {
                        n.set(&f, x.unwrap());
                        continue;
                    }
                    n.set(&f, c);
                }
                for f in n.keys() {
                    if !m.has(&f) {
                        let c = a.as_ref().unwrap_or(n).get(&f).cloned();
                        if let Some(c) = &c {
                            if !has_placeholder(c) {
                                return Err(Tc::new(format!("'{f}' was tracked as literal '{c}' but condition may unset it (&&-short-circuit) \u{2014} cannot prove downstream value")).node(e.ty.clone()));
                            }
                        }
                        An::taint(n, &f);
                    }
                }
                for f in y..t.len() {
                    let c = t[f].clone();
                    if c.argv.first().map(|s| s.as_str()) == Some("read") && !parser_pe_ctx() {
                        for p in c.argv.iter().skip(1) {
                            if !p.starts_with('-') && re_name().is_match(p) {
                                if let Some(g) = n.get(p) {
                                    if !has_placeholder(g) {
                                        return Err(Tc::new(format!("'read {p}' in condition may not execute (||/pipeline/subshell); cannot prove it overwrites tracked literal '{g}'")).node(e.ty.clone()));
                                    }
                                }
                                An::taint(n, p);
                            }
                        }
                        if let Some(x) = n.get("REPLY") {
                            if !has_placeholder(x) {
                                return Err(Tc::new(format!("'read' in condition may write stdin to REPLY; cannot prove it overwrites tracked literal '{x}'")).node(e.ty.clone()));
                            }
                        }
                        An::taint(n, "REPLY");
                    }
                }
            } else {
                self.re(n, &m);
            }
        }
        if let Some(o) = o {
            for d in n.keys() {
                if !o.contains(&d) {
                    n.delete(&d);
                }
            }
        }
        Ok(())
    }
}

fn parser_pe_ctx() -> bool {
    crate::bash_ast::analyze::reading_as_bash()
}

thread_local! {
    pub static READING: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}
pub fn reading_as_bash() -> bool {
    READING.with(|r| r.get() == 2)
}

fn windows_special_path(_e: &str) -> bool {
    false
}

fn word_may_glob(e: &Node) -> bool {
    lre!(re_glob_in, r"[*?[]", "");
    match e.ty.as_str() {
        "word" | "number" => {
            if !re_glob_in().is_match(&e.text) {
                return false;
            }
            let c: Vec<char> = e.text.chars().collect();
            let mut t = 0;
            while t < c.len() {
                if c[t] == '\\' {
                    t += 1;
                } else if re_glob_in().is_match(&c[t].to_string()) {
                    return true;
                }
                t += 1;
            }
            false
        }
        "string" | "raw_string" | "simple_expansion" | "arithmetic_expansion" => false,
        "concatenation" => e.children.iter().any(|t| word_may_glob(t)),
        _ => true,
    }
}

fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

lre!(re_unset_flag_name, r"^[A-Za-z_][A-Za-z0-9_]*$", "");
lre!(re_has_bracket, r"\[", "");

impl An {
    fn unset_command(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap) -> Res<()> {
        let mut o: Vec<String> = Vec::new();
        let a = self.g_count;
        let u = !t.is_empty();
        let mut d = false;
        let mut m = false;
        let mut y = false;
        let mut dummy_r: Vec<String> = Vec::new();
        for h in &e.children {
            match h.ty.as_str() {
                "unset" => {
                    o.push(h.text.clone());
                    y = h.text == "unsetenv";
                }
                "variable_name" => {
                    if !re_name().is_match(&h.text) && !(d && re_name_f().is_match(&h.text)) {
                        return Err(Tc::new(format!("{} operand '{}' is not a plain variable name \u{2014} the shell may expand or evaluate it", o.first().cloned().unwrap_or_else(|| "unset".into()), h.text)).diff());
                    }
                    o.push(h.text.clone());
                    m = true;
                    if d || y {
                        if let Some(f) = self.ut(n.get(&h.text), &format!("'{}' no longer has a statically known value at this unset \u{2014} cannot verify what the command leaves behind", h.text), "unset_command") {
                            return Err(f);
                        }
                        continue;
                    }
                    if writes_unsafe(&h.text) {
                        return Err(Tc::new(format!("'unset' targets shell variable {} (exec-influencing / integer-attr / IFS / PS4)", h.text)).node("unset_command"));
                    }
                    self.ft(n, &h.text, u);
                }
                "word" => {
                    let f = self.b(h, t, n, &mut dummy_r)?;
                    if f.starts_with('-') {
                        if m {
                            return Err(node_tc(h));
                        }
                        if f != "-f" && f != "-v" {
                            return Err(node_tc(h));
                        }
                        if f == "-f" {
                            d = true;
                        }
                        o.push(f);
                        continue;
                    }
                    if !re_unset_flag_name().is_match(&f) {
                        return Err(node_tc(h));
                    }
                    o.push(f.clone());
                    m = true;
                    if d || y {
                        if let Some(c) = self.ut(n.get(&f), &format!("'{f}' no longer has a statically known value at this unset \u{2014} cannot verify what the command leaves behind"), "unset_command") {
                            return Err(c);
                        }
                        continue;
                    }
                    if writes_unsafe(&f) {
                        return Err(Tc::new(format!("'unset' targets shell variable {f} (exec-influencing / integer-attr / IFS / PS4)")).node("unset_command"));
                    }
                    self.ft(n, &f, u);
                }
                "ansi_c_string" | "raw_string" | "string" | "concatenation" => {
                    if re_has_bracket().is_match(&h.text) || h.ty == "ansi_c_string" {
                        return Err(Tc::new(format!("{} operand {} carries a subscript \u{2014} bash and zsh evaluate $(cmd) inside it", o.first().cloned().unwrap_or_else(|| "unset".into()), h.text)).diff());
                    }
                    return Err(node_tc(h));
                }
                _ => return Err(node_tc(h)),
            }
        }
        t.push(Cmd { argv: o, text: e.text.clone(), has_unquoted_glob: has_unquoted_glob(&e.text), carve_out_may_desync_quote_scan: self.g_count != a, ..Default::default() });
        Ok(())
    }
}

lre!(re_zsh_subscript, r"^([\w\u0080-\uffff]*|[-?*@!#])(\[|:[a-zA-Z&])", "");
lre!(re_zsh_subscript_dollar, r"^([\w\u0080-\uffff]*|[-?*@!#$])(\[|:[a-zA-Z&])", "");
lre!(re_colon_mod, r"^:[a-zA-Z&]", "");
lre!(re_pattern_expansion, r#"\$([({\[\w#?!*@$'"+~^=-]|[\u0080-\uffff])|`|[<>]\("#, "");
lre!(re_cond_ampamp_closer, r"\]\].*[;\n&|<>]", "s");
lre!(re_bracket_closers, r"\[(?::[a-zA-Z]+:|=[A-Za-z0-9-]*=|\.[A-Za-z0-9-]*\.|[!^]?)\]\](?!\])", "");
lre!(re_word_ch, r"[A-Za-z0-9_]", "");

fn regex_process_substitution(e: &str) -> bool {
    let c: Vec<char> = e.chars().collect();
    let (mut t, mut n, mut r) = (false, false, false);
    let mut i = 0i64;
    let mut s: Option<char> = None;
    let mut o = 0;
    while o < c.len() {
        let a = c[o];
        if !t && a == '\\' {
            o += 2;
            continue;
        }
        if !n && a == '\'' {
            t = !t;
            o += 1;
            continue;
        }
        if !t && a == '"' {
            n = !n;
            o += 1;
            continue;
        }
        if !t && !n {
            if a == '=' && c.get(o + 1) == Some(&'(') && (r || o == 0 || s == Some('|')) {
                return true;
            }
            if a == '(' {
                i += 1;
            } else if a == ')' {
                i = (i - 1).max(0);
            } else if i == 0 && (a == '|' || a == '&') && s == Some(a) {
                r = true;
            }
            s = Some(a);
        }
        o += 1;
    }
    false
}

fn standalone_closer(e: &str) -> bool {
    let t = re_bracket_closers().replace_all(e, "\0");
    let n = re_word_ch();
    let b: Vec<char> = t.chars().collect();
    let mut r = t.find("]]");
    while let Some(ri) = r {
        let ci = t[..ri].chars().count();
        let i = if ci > 0 { b[ci - 1] } else { '\0' };
        let s = if ci + 2 < b.len() { b[ci + 2] } else { '\0' };
        if !(n.is_match(&i.to_string()) && n.is_match(&s.to_string())) {
            return true;
        }
        r = t[ri + 1..].find("]]").map(|k| k + ri + 1);
    }
    false
}

impl An {
    fn test_operand(&mut self, e: &N, t: &mut Vec<String>, n: &mut Vec<Cmd>, r: &mut OMap, i: &mut Vec<String>, s: bool) -> Res<()> {
        if matches!(e.ty.as_str(), "unary_expression" | "binary_expression" | "negated_expression" | "parenthesized_expression") {
            for o in 0..e.children.len() {
                let a = &e.children[o];
                let next_text = e.children.get(o + 1).map(|x| x.text.as_str()).unwrap_or("");
                if (a.ty == "simple_expansion" || a.ty == "expansion")
                    && (next_text.starts_with('[')
                        || re_colon_mod().is_match(next_text)
                        || (a.children.iter().any(|d| d.ty == "special_variable_name") && re_zsh_subscript_dollar().is_match(next_text)))
                {
                    return Err(Tc::new("zsh $name[expr] / $name:mod in [[ ]] operand \u{2014} recursive eval").diff());
                }
                if s && a.ty == "!" && e.children.get(o + 1).is_some_and(|x| x.start == a.end) {
                    return Err(Tc::new("zsh reads !( in [[ ]] as part of a word").diff());
                }
                self.test_operand(a, t, n, r, i, s)?;
            }
            return Ok(());
        }
        match e.ty.as_str() {
            "test_operator" | "!" | "(" | ")" | "&&" | "||" | "==" | "=" | "!=" | "<" | ">" | "=~" => {
                t.push(e.text.clone());
                Ok(())
            }
            "regex" | "extglob_pattern" => {
                let kind = if e.ty == "extglob_pattern" { "pattern".to_string() } else { e.ty.clone() };
                if re_pattern_expansion().is_match(&e.text) {
                    return Err(Tc::new(format!("[[ ]] {kind} contains expansion / command / process substitution")).diff());
                }
                if e.text.starts_with("=(") {
                    return Err(Tc::new(format!("[[ ]] {kind} contains zsh =(CMD) process substitution")).diff());
                }
                if e.ty == "regex" && regex_process_substitution(&e.text) {
                    return Err(Tc::new(format!("[[ ]] {} contains zsh =(CMD) process substitution", e.ty)).diff());
                }
                if e.ty == "extglob_pattern" {
                    let o: Vec<char> = e.text.chars().collect();
                    let mut a = 0;
                    while a < o.len() {
                        if o[a] == '\\' && a + 1 < o.len() {
                            a += 2;
                            continue;
                        }
                        if o[a] == '&' {
                            return Err(Tc::new("[[ ]] pattern contains unquoted & (zsh splits the word at & at any depth)").diff());
                        }
                        a += 1;
                    }
                }
                if e.ty == "regex" {
                    let o: Vec<char> = e.text.chars().collect();
                    let mut a = 0i64;
                    let mut u = 0usize;
                    while u < o.len() {
                        let d = o[u];
                        if d == '\\' && u + 1 < o.len() {
                            u += 2;
                            continue;
                        }
                        if a == 0 && d == '|' && o.get(u + 1) == Some(&d) {
                            return Err(Tc::new("[[ ]] regex contains glued || (zsh splits it as a cond operator)").diff());
                        }
                        if d == '&' {
                            return Err(Tc::new("[[ ]] regex contains unquoted & (zsh splits the word at & at any depth)").diff());
                        }
                        if d == '"' || d == '\'' {
                            let m = d;
                            u += 1;
                            while u < o.len() && o[u] != m {
                                if m == '"' && o[u] == '\\' && u + 1 < o.len() {
                                    u += 1;
                                }
                                u += 1;
                            }
                            if u < o.len() {
                                u += 1;
                            }
                            continue;
                        }
                        if d == '(' {
                            a += 1;
                        } else if d == ')' {
                            a -= 1;
                            if a < 0 {
                                return Err(Tc::new("[[ ]] regex has unbalanced parentheses (parser desync)").diff());
                            }
                        }
                        u += 1;
                    }
                    if a != 0 {
                        return Err(Tc::new("[[ ]] regex has unbalanced parentheses (parser desync)").diff());
                    }
                }
                if e.text.contains("&&") {
                    return Err(Tc::new("[[ ]] pattern leaf contains `&&` \u{2014} shell cond-lexer divergence (zsh splits the word there)").diff());
                }
                if standalone_closer(&e.text) {
                    return Err(Tc::new("[[ ]] pattern leaf contains a potential standalone `]]` closer \u{2014} shell cond-lexer divergence (zsh may close the conditional early)").diff());
                }
                t.push(e.text.clone());
                Ok(())
            }
            "test_rhs_missing" => Err(Tc::new("Test command comparison is missing its right-hand side \u{2014} parser dropped consumed bytes")),
            _ => {
                let o = match self.b(e, n, r, i) {
                    Ok(o) => o,
                    Err(mut tc) => {
                        if s && true {
                            tc.node_type = None;
                            tc.differential = true;
                        }
                        return Err(tc);
                    }
                };
                if (s && (standalone_closer(&o) || standalone_closer(&e.text))) || re_cond_ampamp_closer().is_match(&o) {
                    let reason = if s {
                        "[[ ]] quoted operand contains `]]` closer or `]]`+separator bytes \u{2014} possible parser quote-state desync"
                    } else {
                        "test command quoted operand contains `]]`+separator bytes \u{2014} possible parser quote-state desync"
                    };
                    return Err(Tc::new(reason).diff());
                }
                t.push(o);
                Ok(())
            }
        }
    }
}

lre!(re_bs_any, r"\\(.)", "s");
lre!(re_bs_any_js, r"\\([\s\S])", "");
lre!(re_colon_mod2, r"^:[a-zA-Z&]", "");
lre!(re_dollar_flags_lead, r"^[+^=~]", "");
lre!(re_gs, r"^(?:[0-9]+|0[xX][0-9a-fA-F]+|[0-9]+#[0-9a-zA-Z]+|[-+*/%^&|~!<>=?:(),]+|<<|>>|\*\*|&&|\|\||[<>=!]=|\$\(\(|\)\))$", "");
lre!(re_opt_start, r"^--?[A-Za-z0-9]", "");
lre!(re_opt_nl, r"^--?[\nA-Za-z0-9_]", "");
lre!(re_quote_chars_sr, r#"["`\\]"#, "");
lre!(re_bs_nl, r"\\\n", "");
lre!(re_bs_dq, r#"\\([$`"\\])"#, "");
lre!(re_trail_nl, r"\n+$", "");

impl An {
    pub fn b(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>) -> Res<String> {
        match e.ty.as_str() {
            "word" => {
                if brace_expansion_word(&e.text) {
                    return Err(Tc::new("Word contains brace expansion syntax").node("word").diff());
                }
                if re_ot().is_match(&e.text) || re_at().is_match(&e.text) {
                    return Err(Tc::new("Brace body contains backslash-escaped brace").node("word").diff());
                }
                if re_ifs().is_match(&e.text) {
                    return Err(Tc::new("Word contains unescaped ` or $ \u{2014} parser missed expansion").node("word").diff());
                }
                if re_mbi().is_match(&e.text) {
                    return Err(Tc::new("Word contains unescaped quote \u{2014} parser absorbed quote into brace-body word").node("word"));
                }
                Ok(unescape_word(&e.text))
            }
            "number" => {
                if !e.children.is_empty() {
                    return Err(Tc::new("Number node contains expansion (NN# arithmetic base syntax)").node(e.children[0].ty.clone()));
                }
                Ok(e.text.clone())
            }
            "raw_string" => Ok(strip_ends_chars(&e.text)),
            "string" => self.dn_string(e, t, n, r),
            "concatenation" => {
                if brace_expansion_word(&e.text) {
                    return Err(Tc::new("Brace expansion").node("concatenation").diff());
                }
                if re_ot().is_match(&e.text) || re_at().is_match(&e.text) {
                    return Err(Tc::new("Brace body contains backslash-escaped brace").node("concatenation").diff());
                }
                let mut i = String::new();
                let mut s = false;
                let mut o = e.start;
                for a in 0..e.children.len() {
                    let u = &e.children[a];
                    if u.start > o {
                        return Err(Tc::new("Concatenation has unparsed bytes between children \u{2014} parser dropped content that shell will see").node("concatenation"));
                    }
                    o = u.end;
                    if u.ty == "word" && u.text.contains('{') {
                        s = true;
                    }
                    let next = e.children.get(a + 1).map(|x| x.text.as_str()).unwrap_or("");
                    if (u.ty == "simple_expansion" || u.ty == "expansion") && (next.starts_with('[') || re_colon_mod2().is_match(next)) {
                        return Err(Tc::new("zsh $name[expr] / $name:mod in bare concatenation \u{2014} recursive eval").node("concatenation").diff());
                    }
                    let d = self.b(u, t, n, r)?;
                    i.push_str(&d);
                }
                if s && (i.contains(',') || i.contains("..")) {
                    return Err(Tc::new("Brace expansion (unquoted `{` in concatenation with `,`/`..`)").node("concatenation"));
                }
                if re_afs().is_match(&i) {
                    return Err(Tc::new("zsh ~[ dynamic directory syntax (post-collapse)").node("concatenation").diff());
                }
                if re_lfs().is_match(&i) {
                    return Err(Tc::new("zsh =cmd expansion (post-collapse)").node("concatenation").diff());
                }
                Ok(i)
            }
            "arithmetic_expansion" => {
                self.m_count += 1;
                if let Some(i) = arithmetic_literal_check(e) {
                    return Err(i);
                }
                Ok(TRACKED.to_string())
            }
            "simple_expansion" => {
                self.m_count += 1;
                self.we(e, n, false)
            }
            _ => Err(node_tc(e)),
        }
    }
}

fn unescape_word(e: &str) -> String {
    // e.replace(/\\(.)/g, "$1")  (no `s` flag: `.` excludes line terminators)
    let c: Vec<char> = e.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] == '\\' && i + 1 < c.len() && !matches!(c[i + 1], '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            out.push(c[i + 1]);
            i += 2;
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

fn strip_ends_chars(e: &str) -> String {
    let c: Vec<char> = e.chars().collect();
    if c.len() < 2 { String::new() } else { c[1..c.len() - 1].iter().collect() }
}

fn arithmetic_literal_check(e: &Node) -> Option<Tc> {
    for t in &e.children {
        if t.children.is_empty() {
            if !re_gs().is_match(&t.text) {
                return Some(Tc::new(format!("Arithmetic expansion references variable or non-literal: {}", t.text)).node("arithmetic_expansion"));
            }
            continue;
        }
        match t.ty.as_str() {
            "binary_expression" | "unary_expression" | "ternary_expression" | "parenthesized_expression" => {
                if let Some(n) = arithmetic_literal_check(t) {
                    return Some(n);
                }
            }
            _ => return Some(node_tc(t)),
        }
    }
    None
}

impl An {
    fn we(&mut self, e: &Node, t: &OMap, n: bool) -> Res<String> {
        let mut r: Option<String> = None;
        let mut i = false;
        for u in &e.children {
            if u.ty == "variable_name" {
                r = Some(u.text.clone());
                break;
            }
            if u.ty == "special_variable_name" {
                r = Some(u.text.clone());
                i = true;
                break;
            }
        }
        let Some(r) = r else { return Err(node_tc(e)) };
        let s = t.get(&r);
        self.xe += s.map(|x| x.encode_utf16().count() as i64).unwrap_or(0);
        let o = if self.xe > 65536 { Some(too_complex_root_unreachable(e)) } else { None };
        if let Some(o) = o {
            return Err(o);
        }
        let a = s.map(|x| self.ke(x));
        if let Some(a) = a {
            if a.contains(UNCERTAIN) {
                let mut u = node_tc(e);
                if !self.divergent {
                    u.divergent_shape = true;
                }
                return Err(u);
            }
            if special_dynamic(&r) {
                return if n && NO_ASSIGN_VARS.contains(&r.as_str()) && r != "BASHPID" { Ok(TRACKED.to_string()) } else { Err(node_tc(e)) };
            }
            if has_placeholder(&a) {
                if !n {
                    return Err(node_tc(e));
                }
                self.uses_assigned = self.uses_assigned || r == "ANTHROPIC_API_KEY" || (a != TRACKED && a != CMDSUB);
                return Ok(a);
            }
            if !n {
                if a.is_empty() {
                    return Err(node_tc(e));
                }
                if re_ut_glob().is_match(&a) {
                    return Err(node_tc(e));
                }
            }
            self.uses_assigned = true;
            return Ok(a);
        }
        if r == "HOME" {
            let u = home_dir();
            if !n && (u.is_empty() || re_ut_glob().is_match(&u)) {
                return Err(node_tc(e));
            }
            return Ok(u);
        }
        if n {
            if NO_ASSIGN_VARS.contains(&r.as_str()) {
                return Ok(TRACKED.to_string());
            }
            lre!(re_digits_only, r"^[0-9]+$", "");
            if i && (matches!(r.as_str(), "?" | "$" | "!" | "#" | "0" | "-") || re_digits_only().is_match(&r)) {
                if r == "!" && !self.bg_op && true {
                    self.uses_assigned = true;
                    self.reads_unset_pid = true;
                    if self.unset_pid_empty {
                        return Ok(String::new());
                    }
                }
                return Ok(TRACKED.to_string());
            }
        }
        Err(node_tc(e))
    }
}

lre!(re_ut_glob, r"[ \t\n*?[]", "");

fn home_dir() -> String {
    crate::platform::home_string()
}

thread_local! { static EXPANSION_LIMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

pub(crate) fn expansion_limit_exceeded(command: &str) -> bool {
    // A literal command that fits the source limit cannot contain a longer word.
    if !command.contains(['$', '`']) { return false; }
    EXPANSION_LIMIT.with(|hit| {
        let previous = hit.replace(false);
        analyze(command);
        hit.replace(previous)
    })
}

fn too_complex_root_unreachable(e: &Node) -> Tc {
    EXPANSION_LIMIT.with(|hit| hit.set(true));
    node_tc(e)
}

lre!(re_cat_heredoc_a, r"^--?[A-Za-z0-9]", "");
lre!(re_dollar_text_lead, r"^\[", "");

impl An {
    fn dn_string(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>) -> Res<String> {
        let mut i = String::new();
        let mut s: i64 = -1;
        let mut o = false;
        let mut a = false;
        let mut u = false;
        let bytes = e.text.as_bytes();
        for (idx, m) in e.children.iter().enumerate() {
            if s != -1 && m.start as i64 > s {
                let y = String::from_utf8_lossy(&bytes[(s as usize - e.start)..(m.start - e.start)]).into_owned();
                if y.contains('`') {
                    return Err(Tc::new("Unanalyzable backtick body in double-quoted string gap \u{2014} shell-evaluated value unknown").node("string").diff());
                }
                if !y.is_empty() {
                    i.push_str(&y);
                    a = true;
                }
            }
            s = m.end as i64;
            match m.ty.as_str() {
                "\"" => {}
                "string_content" => {
                    let x = re_bs_nl().replace_all(&m.text, "");
                    i.push_str(&re_bs_dq().replace_all(&x, "$1"));
                    a = true;
                }
                "$" => {
                    let h = e.children.get(idx + 1);
                    if let Some(h) = h {
                        if h.ty == "string_content" {
                            if h.text.starts_with('[') {
                                return Err(Tc::new("Legacy $[...] arithmetic inside double-quotes \u{2014} recursive subscript eval").node("string").diff());
                            }
                            if re_dollar_flags_lead().is_match(&h.text) {
                                return Err(Tc::new("zsh $+/$^/$=/$~ prefix-flag expansion \u{2014} value defeats downstream content checks").node("string").diff());
                            }
                            let f = if idx > 0 { e.children.get(idx - 1) } else { None };
                            if re_colon_mod2().is_match(&h.text)
                                && f.is_some_and(|f| f.ty == "simple_expansion" && f.end == m.start && f.children.iter().any(|c| c.ty == "special_variable_name"))
                            {
                                return Err(Tc::new("zsh \"$name[expr]\" / \"$name:mod\" inside double-quotes \u{2014} recursive eval").node("string").diff());
                            }
                        }
                    }
                    i.push('$');
                    a = true;
                }
                "command_substitution" => {
                    let y = cat_heredoc_value(m);
                    match y {
                        CatHeredoc::Dangerous => return Err(node_tc(m)),
                        CatHeredoc::Body(y) => {
                            let f = re_trail_nl().replace_all(&y, "");
                            if re_quote_chars_sr().is_match(&m.text) {
                                self.g_count += 1;
                            }
                            if f.contains('\n') {
                                if re_cat_heredoc_a().is_match(&format!("{i}{f}")) {
                                    return Err(Tc::new("cat-heredoc body would make the argument start with option syntax").node("command_substitution"));
                                }
                                self.le_count += 1;
                                i.push('\n');
                                i.push_str(CMDSUB);
                                a = true;
                                continue;
                            }
                            self.le_count += 1;
                            i.push_str(&f);
                            a = true;
                            continue;
                        }
                        CatHeredoc::None => {}
                    }
                    self.kt(m, t, n, r)?;
                    self.m_count += 1;
                    i.push_str(CMDSUB);
                    o = true;
                }
                "simple_expansion" => {
                    self.m_count += 1;
                    let y = self.we(m, n, true)?;
                    {
                        let h = e.children.get(idx + 1);
                        let f = m.children.iter().any(|c| c.ty == "special_variable_name");
                        if let Some(h) = h {
                            if h.ty == "string_content" && (h.text.starts_with('[') || re_colon_mod2().is_match(&h.text) || (f && re_zsh_subscript().is_match(&h.text))) {
                                return Err(Tc::new("zsh \"$name[expr]\" / \"$name:mod\" inside double-quotes \u{2014} recursive eval").node("string").diff());
                            }
                        }
                    }
                    if has_placeholder(&y) {
                        o = true;
                    } else if !y.is_empty() {
                        a = true;
                    } else {
                        u = true;
                    }
                    i.push_str(&y);
                }
                "arithmetic_expansion" => {
                    if let Some(y) = arithmetic_literal_check(m) {
                        return Err(y);
                    }
                    self.m_count += 1;
                    i.push_str(TRACKED);
                    o = true;
                }
                _ => return Err(node_tc(m)),
            }
        }
        if o && strip_placeholders(&i).chars().count() <= 1 {
            return Err(node_tc(e));
        }
        if !a && !o && !u && e.text.chars().count() > 2 {
            let m = strip_ends_chars(&e.text);
            if m.contains('`') || m.contains("$(") {
                return Err(Tc::new("Delimiters-only string node contains unparsed command substitution").node("string").diff());
            }
            return Ok(m);
        }
        Ok(i)
    }
}

enum CatHeredoc {
    None,
    Dangerous,
    Body(String),
}

lre!(re_proc_environ, r"\/proc\/.*\/environ", "");

fn cat_heredoc_value(e: &Node) -> CatHeredoc {
    let mut t: Option<&N> = None;
    for i in &e.children {
        if i.ty == "$(" || i.ty == ")" {
            continue;
        }
        if i.ty == "redirected_statement" && t.is_none() {
            t = Some(i);
        } else {
            return CatHeredoc::None;
        }
    }
    let Some(t) = t else { return CatHeredoc::None };
    let mut n = false;
    let mut r: Option<String> = None;
    for i in &t.children {
        if i.ty == "command" {
            let s: Vec<&N> = i.children.iter().collect();
            if s.len() != 1 {
                return CatHeredoc::None;
            }
            let o = s[0];
            if o.ty != "command_name" || o.text != "cat" {
                return CatHeredoc::None;
            }
            n = true;
        } else if i.ty == "heredoc_redirect" {
            if heredoc_check_static(i).is_some() {
                return CatHeredoc::None;
            }
            for s in &i.children {
                if s.ty == "<<-" {
                    return CatHeredoc::None;
                }
                if s.ty == "heredoc_body" {
                    r = Some(s.text.clone());
                }
            }
        } else {
            return CatHeredoc::None;
        }
    }
    let (true, Some(r)) = (n, r) else { return CatHeredoc::None };
    if re_proc_environ().is_match(&r) {
        return CatHeredoc::Dangerous;
    }
    if awk_program_refusal(&r).is_some() {
        return CatHeredoc::Dangerous;
    }
    CatHeredoc::Body(r)
}

lre!(re_heredoc_plain, r"^(?:(?!(?:case|esac)$)\w+|'[^'\\\s()]+'|\x22[^\x22$`\\\s()]+\x22)$", "");
lre!(re_fs, r"`|\\[$`\\\n]", "");
lre!(re_ds, r"\$(?:[A-Za-z_][A-Za-z0-9_]*(?![A-Za-z0-9_\u0080-\uffff])|\{[A-Za-z_][A-Za-z0-9_]*\})(?!\[|:[A-Za-z&])", "");
lre!(re_nl_tab_strip, r"^\t+", "");
lre!(re_term_meta, r"[)`}]", "");
lre!(re_space_tab, r"[ \t\n]", "");
lre!(re_space_tab2, r"[ \t]", "");

const HEREDOC_PARTS: [&str; 6] = ["heredoc_start", "heredoc_body", "<<", "<<-", "heredoc_end", "file_descriptor"];
fn heredoc_check(e: &Node, mut ctx: Option<(&mut An, &OMap)>, n: Option<&N>) -> Option<Tc> {
    let mut r: Option<String> = None;
    let mut i: Option<String> = None;
    let mut s: Option<&N> = None;
    let mut o = false;
    for u in &e.children {
        if HEREDOC_PARTS.contains(&u.ty.as_str()) {
            match u.ty.as_str() {
                "heredoc_start" => r = Some(u.text.clone()),
                "heredoc_body" => s = Some(u),
                "<<-" => o = true,
                "heredoc_end" => i = Some(u.text.clone()),
                _ => {}
            }
        } else if n.is_some_and(|nn| Rc::ptr_eq(nn, u))
            && u.children.last().map(|c| c.ty.as_str()) == Some("command")
            && u.children.iter().all(|d| d.ty == "|" || (d.ty == "command" && !d.children.iter().any(|m| m.ty.ends_with("_redirect"))))
        {
            // the trailing pipeline is checked by the caller
        } else if matches!(u.ty.as_str(), "file_redirect" | "pipeline") {
            let d = node_tc(u);
            return Some(Tc { after_heredoc_delimiter: true, ..d });
        } else {
            return Some(Tc::new("Text after the heredoc start on the same line cannot be statically analyzed"));
        }
    }
    let Some(s) = s else { return Some(Tc::new("Heredoc body was not scanned by the parser").node("heredoc_redirect")) };
    if let Some(n) = n {
        let u = bytes_str(&e.text, 0, s.start - e.start);
        let idx = e.children.iter().position(|c| Rc::ptr_eq(c, s)).unwrap_or(0);
        let d: String = e.children[..idx].iter().map(|m| format!("{}{}", if Rc::ptr_eq(m, n) { "|" } else { "" }, m.text)).collect();
        let first_nl = u.find('\n').map(|k| k as i64).unwrap_or(-1);
        if first_nl != u.len() as i64 - 1 || u.contains('\\') || re_space_tab().replace_all(&u, "") != re_space_tab2().replace_all(&d, "") {
            return Some(Tc::new("More than a pipeline follows the heredoc delimiter on its line"));
        }
    }
    let a = r.as_ref().is_some_and(|r| (r.starts_with('\'') && r.ends_with('\'')) || (r.starts_with('"') && r.ends_with('"')) || r.starts_with('\\'));
    if !a {
        let u: Vec<&N> = s.children.iter().filter(|m| m.ty != "heredoc_content").collect();
        let dollar_count = s.text.matches('$').count();
        let ds_count = re_ds().find_all(&s.text).len();
        let mut ok = false;
        if let (Some((an, tm)), Some(rr), Some(ii)) = (ctx.as_mut(), r.as_ref(), i.as_ref()) {
            if an.plain_unquoted_heredocs
                && re_name().is_match(rr)
                && ii == rr
                && !re_fs().is_match(&s.text)
                && dollar_count == u.len()
                && ds_count == u.len()
            {
                let mut all = true;
                for m in &u {
                    an.m_count += 1;
                    if !((m.ty == "simple_expansion" || m.ty == "expansion") && an.we_ok(m, tm)) {
                        all = false;
                        break;
                    }
                }
                ok = all;
            }
        }
        if !ok {
            return Some(Tc::new("Heredoc with unquoted delimiter undergoes shell expansion").node("heredoc_redirect").diff());
        }
    }
    if let Some(r) = &r {
        if (r.starts_with('\'') || r.starts_with('"')) && strip_ends_chars(r).contains('\\') {
            return Some(Tc::new("Quoted heredoc delimiter contains backslash").node("heredoc_redirect"));
        }
    }
    if a {
        for u in &s.children {
            if u.ty != "heredoc_content" {
                return Some(node_tc(u));
            }
        }
    }
    if let Some(r) = &r {
        let u: String = if !a { r.clone() } else if r.starts_with('\\') { r.chars().skip(1).collect() } else { strip_ends_chars(r) };
        if !u.is_empty() {
            if o && u.starts_with('\t') {
                return Some(Tc::new("Heredoc uses <<- with a tab-prefixed delimiter").node("heredoc_redirect"));
            }
            for d in s.text.split('\n') {
                let m: String = if o { re_nl_tab_strip().replace_all(d, "") } else { d.to_string() };
                if !m.starts_with(&u) {
                    continue;
                }
                let y = &m[u.len()..];
                if re_term_meta().is_match(y) {
                    return Some(Tc::new("Heredoc body line starts with the delimiter and contains a shell metacharacter bash may treat as a terminator").node("heredoc_redirect"));
                }
            }
        }
    }
    None
}

fn heredoc_check_static(e: &Node) -> Option<Tc> {
    heredoc_check(e, None, None)
}

impl An {
    fn we_ok(&mut self, m: &Node, t: &OMap) -> bool {
        self.we(m, t, true).is_ok()
    }

    fn on_herestring(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>) -> Res<()> {
        for i in &e.children {
            if i.ty == "<<<" {
                continue;
            }
            if i.ty == "variable_name" {
                return Err(Tc::new(format!("Redirect uses {} fd-variable assignment \u{2014} modifies shell variable as side effect", fd_variable_label(&i.text))));
            }
            let s = self.b(i, t, n, r)?;
            if re_nl_hash().is_match(&s) {
                return Err(node_tc(i));
            }
        }
        Ok(())
    }
}

lre!(re_nl_hash, r"\n[^\S\n]*#", "");

lre!(re_target_plain, r"^[A-Za-z0-9./_-]+$", "");
lre!(re_word_dollar, r"(?:^|[^\\])(?:\\\\)*[`$]", "");

impl An {
    fn we_redirect(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>) -> Res<Redirect> {
        let i = self.m_count;
        let s = self.le_count;
        let mut o: Option<&'static str> = None;
        let mut a: Option<String> = None;
        let mut u: Option<f64> = None;
        if let Some(d) = file_redirect_shape(e) {
            return Err(d);
        }
        for d in &e.children {
            if d.ty == "file_descriptor" {
                u = d.text.parse::<f64>().ok();
            } else if d.ty == "variable_name" {
                return Err(Tc::new(format!("Redirect uses {} fd-variable assignment \u{2014} modifies shell variable as side effect", d.text)));
            } else if let Some(op) = REDIRECT_OPS.iter().find(|x| **x == d.ty.as_str()) {
                o = Some(op);
            } else if d.ty == ">&-" || d.ty == "<&-" {
                if e.children.iter().any(|m| !Rc::ptr_eq(m, d) && m.ty != "file_descriptor") {
                    return Err(Tc::new("Close-fd redirect is followed by a word \u{2014} bash passes it to the command as a hidden argument"));
                }
                return Err(node_tc(d));
            } else if a.is_some() {
                return Err(Tc::new("Redirect has multiple targets \u{2014} post-redirect args swallowed"));
            } else if (o == Some(">&") || o == Some("<&")) && d.text.starts_with('-') {
                return Err(Tc::new("Redirect target after >& or <& starts with - \u{2014} bash treats the dash as close-fd and passes the rest to the command as a hidden argument"));
            } else if d.ty == "word" || d.ty == "number" {
                if !d.children.is_empty() {
                    return Err(node_tc(d));
                }
                if brace_expansion_word(&d.text) {
                    return Err(node_tc(d));
                }
                if re_ot().is_match(&d.text) {
                    return Err(node_tc(d));
                }
                if re_at().is_match(&d.text) {
                    return Err(node_tc(d));
                }
                if re_word_dollar().is_match(&d.text) {
                    return Err(node_tc(d));
                }
                a = Some(unescape_word_nl(&d.text));
            } else if d.ty == "raw_string" {
                a = Some(strip_ends_chars(&d.text));
            } else if d.ty == "string" {
                a = Some(self.dn_string(d, t, n, r)?);
            } else if d.ty == "concatenation" {
                let m = self.b(d, t, n, r)?;
                if re_word_dollar().is_match(&d.text) {
                    return Err(Tc::new("Redirect target concatenation contains $/` \u{2014} unanalyzable gap or substitution").node("concatenation"));
                }
                a = Some(m);
            } else {
                return Err(node_tc(d));
            }
        }
        let (Some(o), Some(a)) = (o, a) else { return Err(Tc::new("Unrecognized redirect shape")) };
        if has_placeholder(&a) {
            return Err(Tc::new("Redirect target contains $(cmd) output \u{2014} path is runtime-determined").node(e.ty.clone()));
        }
        if a.contains('\n') {
            return Err(Tc::new("Redirect target contains newline \u{2014} potential path traversal").node(e.ty.clone()));
        }
        if a.starts_with('!') {
            return Err(Tc::new("Redirect target starts with ! \u{2014} zsh clobber or history expansion").node(e.ty.clone()));
        }
        if a.starts_with('=') {
            return Err(Tc::new("Redirect target starts with = \u{2014} zsh expands to PATH binary").node(e.ty.clone()));
        }
        if (o == ">&" || o == "<&") && a.starts_with('-') {
            return Err(Tc::new("Redirect target after >& or <& starts with - \u{2014} bash treats the dash as close-fd and passes the rest to the command as a hidden argument"));
        }
        if o == ">&" && !re_target_plain().is_match(&a) {
            return Err(Tc::new("bash `>&` applies a second word-expansion pass to its target \u{2014} path cannot be statically validated").node(e.ty.clone()));
        }
        Ok(Redirect { op: o.to_string(), target: a, fd: u, target_source_literal: self.m_count == i && self.le_count == s })
    }
}

fn unescape_word_nl(e: &str) -> String {
    let c: Vec<char> = e.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] == '\\' && i + 1 < c.len() {
            if c[i + 1] != '\n' {
                out.push(c[i + 1]);
            }
            i += 2;
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

lre!(re_ps4_safe, r"^[A-Za-z0-9 _+:./=\[\]-]*$", "");
lre!(re_ps4_ref, r"\$\{[A-Za-z_][A-Za-z0-9_]*\}", "");

impl An {
    fn mt(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>) -> Res<Assign> {
        let mut i: Option<String> = None;
        let mut s = String::new();
        let mut o = false;
        for a in &e.children {
            if a.ty == "variable_name" {
                i = Some(a.text.clone());
            } else if a.ty == "=" || a.ty == "+=" {
                o = a.ty == "+=";
                continue;
            } else if a.ty == "command_substitution" {
                self.kt(a, t, n, r)?;
                s = CMDSUB.to_string();
            } else if a.ty == "simple_expansion" {
                s = self.we(a, n, true)?;
            } else {
                s = self.b(a, t, n, r)?;
            }
        }
        let Some(i) = i else { return Err(Tc::new("Variable assignment without name").node("variable_assignment")) };
        if !re_name().is_match(&i) {
            return Err(Tc::new(format!("Invalid variable name (bash treats as command): {i}")).node("variable_assignment"));
        }
        if i == "IFS" {
            return Err(Tc::new("IFS assignment changes word-splitting \u{2014} cannot model statically").node("variable_assignment"));
        }
        if i == "PS4" || i == "PROMPT4" {
            if o {
                return Err(Tc::new("PS4 += cannot be statically verified \u{2014} combine into a single PS4= assignment").node("variable_assignment"));
            }
            if has_placeholder(&s) {
                return Err(Tc::new("PS4 value derived from cmdsub/variable \u{2014} runtime unknowable").node("variable_assignment"));
            }
            if !re_ps4_safe().is_match(&re_ps4_ref().replace_all(&s, "")) {
                return Err(Tc::new("PS4 value outside safe charset \u{2014} only ${VAR} refs and [A-Za-z0-9 _+:.=/[]-] allowed").node("variable_assignment"));
            }
        }
        if s.contains('~') && !self.divergent {
            return Err(Tc::new("Tilde in assignment value \u{2014} bash may expand at assignment time").node("variable_assignment"));
        }
        Ok(Assign { name: i, value: s, is_append: o })
    }

    fn kt(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>) -> Res<()> {
        if self.plain_unquoted_heredocs && has_type(e, "heredoc_redirect") {
            return Err(node_tc(e));
        }
        let mut i = n.clone();
        let s = t.len();
        let mut o = false;
        {
            let a = e.text.as_bytes();
            let ok = |y: u8| matches!(y, 32 | 9 | 10 | 13 | 59 | 38);
            let d = |y: usize, h: usize| -> bool {
                let mut f = y;
                while f < h {
                    let c = a.get(f).copied().unwrap_or(0);
                    if ok(c) {
                        f += 1;
                    } else if c == 92 && (a.get(f + 1) == Some(&10) || (a.get(f + 1) == Some(&13) && a.get(f + 2) == Some(&10))) {
                        f += if a.get(f + 1) == Some(&13) { 3 } else { 2 };
                    } else {
                        return false;
                    }
                }
                true
            };
            let mut m = 0usize;
            for y in &e.children {
                let h = y.start - e.start;
                if !d(m, h) {
                    return Err(Tc::new("command substitution contains bytes no parsed node accounts for"));
                }
                m = y.end - e.start;
            }
            if !d(m, a.len()) {
                return Err(Tc::new("command substitution contains bytes no parsed node accounts for"));
            }
        }
        for a in &e.children {
            if a.ty == "$(" || a.ty == "`" || a.ty == ")" {
                continue;
            }
            if a.ty != "comment" {
                o = true;
            }
            self.i(a, t, &mut i, r, false, false)?;
        }
        if o && t.len() == s {
            push_true(t, e);
        }
        Ok(())
    }

    fn en(&mut self, e: &N, t: &[Cmd], n: &OMap, r: &[String]) -> Res<Vec<String>> {
        if !self.later_pass || self.loop_node == Some(Rc::as_ptr(e)) {
            return Ok(Vec::new());
        }
        if self.loop_depth >= 5 {
            return Err(Tc::new("Loops nested too deeply to follow the variables they change").node(e.ty.clone()));
        }
        let mut i = n.clone();
        let s = self.loop_node;
        let o = self.uses_assigned;
        let a = self.uncertain_write;
        let u = self.decl_count;
        let d = self.decl_exports.clone();
        let m = self.tracked_vals.clone();
        let y = self.k_flag;
        self.tracked_vals = m.clone();
        self.loop_node = Some(Rc::as_ptr(e));
        self.loop_depth += 1;
        let mut tt: Vec<Cmd> = t.to_vec();
        let mut rr: Vec<String> = r.to_vec();
        let h = self.i(e, &mut tt, &mut i, &mut rr, false, false);
        self.loop_depth -= 1;
        self.loop_node = s;
        self.uses_assigned = o;
        self.uncertain_write = a;
        self.decl_count = u;
        self.decl_exports = d;
        self.tracked_vals = m;
        self.k_flag = y;
        h?;
        Ok(n.keys().into_iter().filter(|f| i.get(f) != n.get(f)).collect())
    }

    fn pe(&self, e: &Node, t: &mut OMap) {
        pe_walk(e, t, self.decl_prefix.is_none(), self.divergent)
    }
}

lre!(re_pe_flags, r"^-[fvn]+$", "");
lre!(re_unset_name_bs, r"^\\?[A-Za-z_][A-Za-z0-9_]*$", "");
lre!(re_cmd_assign_head, r"^[A-Za-z_]\w*(\[[^\]]*\])?\+?=", "");
lre!(re_assign_name, r"^[A-Za-z_][A-Za-z0-9_]*", "");
lre!(re_read_opts, r"^-[dnOsuCc]$", "");
lre!(re_decl_assign_eq, r"^([A-Za-z_][A-Za-z0-9_]*)\+?=", "");
lre!(re_dash_pvv, r"^-[-pvV]*$", "");
lre!(re_p_in, r"p", "");

const WRAPPERS: [&str; 5] = ["command", "builtin", "noglob", "nocorrect", "time"];
const PEND: [&str; 3] = ["builtin", "command", "noglob"];
const READ_ARG_FLAGS: [&str; 7] = ["-p", "-d", "-n", "-N", "-t", "-u", "-i"];
const DECL_NAMES: [&str; 5] = ["declare", "typeset", "local", "export", "readonly"];
const DECL_NAMES_EXT: [&str; 8] = ["declare", "typeset", "local", "export", "readonly", "integer", "float", "private"];
const NO_VAR_CMDS: [&str; 11] = [":", "break", "continue", "return", "exit", "shift", "times", "set", "export", "readonly", "unset"];
lre!(re_plain_env_word, r"^[A-Za-z_][A-Za-z0-9_]*\+?=[A-Za-z0-9_.,:/@%+=-]*$", "");

fn tn_taint(e: &[N], t: &mut OMap) {
    let all = |t: &mut OMap| {
        for r in t.keys() {
            An::taint(t, &r);
        }
    };
    for r in e {
        if r.ty == "unset" && r.text == "unsetenv" {
            return;
        }
        if r.ty == "unset" || matches!(r.ty.as_str(), "file_redirect" | "heredoc_redirect" | "herestring_redirect") {
            continue;
        }
        if r.ty == "variable_name" {
            An::taint(t, &r.text.replace('\\', ""));
            continue;
        }
        if r.ty == "word" {
            if r.text.starts_with('-') {
                if r.text == "--" || re_pe_flags().is_match(&r.text) {
                    continue;
                }
                all(t);
                continue;
            }
            if re_unset_name_bs().is_match(&r.text) {
                let name = r.text.strip_prefix('\\').unwrap_or(&r.text).to_string();
                An::taint(t, &name);
                continue;
            }
        }
        all(t);
    }
}

fn literal_text(e: &Node) -> Option<String> {
    match e.ty.as_str() {
        "word" | "number" => Some(unescape_word(&e.text)),
        "raw_string" => Some(strip_ends_chars(&e.text)),
        "string" => {
            let t: Vec<&N> = e.children.iter().filter(|n| n.ty != "\"").collect();
            if t.is_empty() {
                return Some(String::new());
            }
            if t.len() == 1 && t[0].ty == "string_content" {
                return Some(t[0].text.clone());
            }
            None
        }
        "concatenation" => {
            let mut t = String::new();
            for n in &e.children {
                t.push_str(&literal_text(n)?);
            }
            Some(t)
        }
        _ => None,
    }
}

fn pe_walk(e: &Node, t: &mut OMap, decl_prefix_unset: bool, divergent: bool) {
    if matches!(e.ty.as_str(), "function_definition" | "subshell" | "command_substitution" | "process_substitution") {
        return;
    }
    if e.ty == "pipeline" {
        let mut n: Option<&N> = None;
        for r in &e.children {
            if !LIST_SEPARATORS.contains(&r.ty.as_str()) {
                n = Some(r);
            }
        }
        if let Some(n) = n {
            pe_walk(n, t, decl_prefix_unset, divergent);
        }
        return;
    }
    if e.ty == "list" || e.ty == "program" {
        let n = &e.children;
        for r in 0..n.len() {
            let i = &n[r];
            if LIST_SEPARATORS.contains(&i.ty.as_str()) {
                continue;
            }
            let s = r + 1;
            if n.get(s).map(|x| x.ty.as_str()) == Some("&") {
                continue;
            }
            pe_walk(i, t, decl_prefix_unset, divergent);
        }
        return;
    }
    if e.ty == "variable_assignment" {
        for n in &e.children {
            if n.ty == "variable_name" {
                An::taint(t, &n.text);
                break;
            }
        }
    }
    if e.ty == "for_statement" {
        for n in &e.children {
            if n.ty == "variable_name" {
                An::taint(t, &n.text);
                break;
            }
        }
    }
    if e.ty == "unset_command" {
        tn_taint(&e.children, t);
    }
    if e.ty == "command" {
        let mut n: Option<String> = None;
        let mut r: Option<&N> = None;
        let mut i: Vec<String> = Vec::new();
        let mut s: Vec<&N> = Vec::new();
        let mut o = false;
        for c in &e.children {
            if c.ty == "command_name" {
                r = Some(c);
                n = literal_text(c.children.first().unwrap_or(c));
                o = true;
            } else if !o || matches!(c.ty.as_str(), "file_redirect" | "herestring_redirect" | "heredoc_redirect") {
            } else {
                i.push(literal_text(c).unwrap_or_default());
                s.push(c);
            }
        }
        let mut a = false;
        let mut u: Option<String> = None;
        // Words and nodes consumed from the front, dropped once at the end.
        let (mut ic, mut sc) = (0usize, 0usize);
        while n.as_deref().is_some_and(|nn| WRAPPERS.contains(&nn) || nn == "!") {
            let nn = n.clone().unwrap();
            if (u.as_deref() == Some("builtin") || u.as_deref() == Some("command")) && nn != "builtin" && nn != "command" && nn != "noglob" {
                a = true;
            }
            let mut c: Option<String> = if nn == "!" { None } else { Some(nn.clone()) };
            while ic < i.len() {
                let x = i[ic].clone();
                if re_dash_pvv().is_match(&x) {
                    if re_v_in().is_match(&x) || (c.as_deref() == Some("builtin") && re_p_in().is_match(&x)) {
                        a = true;
                    }
                    ic += 1;
                    sc += 1;
                } else if re_cmd_assign_head().is_match(&x) {
                    if c.as_deref().is_some_and(|cc| PEND.contains(&cc)) && ((re_plain_env_word().is_match(&x) && !has_placeholder(&x)) || divergent) {
                        a = true;
                    }
                    let p = re_assign_name().find_from(&x, 0).map(|(s0, e0)| x[s0..e0].to_string()).unwrap_or_default();
                    An::taint(t, &p);
                    ic += 1;
                    sc += 1;
                    c = None;
                } else {
                    break;
                }
            }
            u = c;
            n = if ic < i.len() {
                ic += 1;
                Some(std::mem::take(&mut i[ic - 1]))
            } else {
                None
            };
            if sc < s.len() {
                sc += 1;
            }
        }
        i.drain(..ic);
        s.drain(..sc.min(s.len()));
        let d = i.clone();
        let m = |c: &str, t: &mut OMap| {
            if re_name().is_match(c) {
                An::taint(t, c);
            }
        };
        if n.as_deref() == Some("read") && !reading_as_bash() {
            An::taint(t, "REPLY");
            let mut c = 0usize;
            let mut x = false;
            while c < d.len() {
                let p = d[c].clone();
                if !x && p == "--" {
                    x = true;
                    c += 1;
                    continue;
                }
                if !x && p.starts_with('-') {
                    if READ_ARG_FLAGS.contains(&p.as_str()) {
                        c += 2;
                        continue;
                    }
                    let mut g = false;
                    let pc: Vec<char> = p.chars().collect();
                    for ri in 1..pc.len() {
                        let ch_ = pc[ri];
                        if ch_ == 'a' || ch_ == 'A' {
                            let arg = if ri < pc.len() - 1 { pc[ri + 1..].iter().collect::<String>() } else { d.get(c + 1).cloned().unwrap_or_default() };
                            m(&arg, t);
                            g = ri == pc.len() - 1;
                            break;
                        }
                        if READ_ARG_FLAGS.contains(&format!("-{ch_}").as_str()) {
                            g = ri == pc.len() - 1;
                            break;
                        }
                    }
                    c += if g { 2 } else { 1 };
                    continue;
                }
                m(&p, t);
                c += 1;
            }
        } else if n.as_deref() == Some("mapfile") || n.as_deref() == Some("readarray") {
            An::taint(t, "MAPFILE");
            let mut c = 0;
            while c < d.len() {
                let x = d[c].clone();
                if x.starts_with('-') {
                    if re_read_opts().is_match(&x) {
                        c += 1;
                    }
                    c += 1;
                    continue;
                }
                m(&x, t);
                c += 1;
            }
        } else if n.as_deref() == Some("unset") && !a {
            let owned: Vec<N> = s.iter().map(|x| (*x).clone()).collect();
            tn_taint(&owned, t);
        }
        let y = r.and_then(|r| r.children.first());
        let h = y.and_then(|y| if y.ty == "word" { Some(unescape_word(&y.text)) } else { None });
        let f = h.as_deref().is_some_and(|h| !NO_VAR_CMDS.contains(&h) && !WRAPPERS.contains(&h) && !(if decl_prefix_unset { DECL_NAMES.contains(&h) } else { DECL_NAMES_EXT.contains(&h) }));
        for c in &e.children {
            if c.ty != "variable_assignment" || !f {
                pe_walk(c, t, decl_prefix_unset, divergent);
            }
        }
        return;
    }
    if e.ty == "declaration_command" {
        for n in &e.children {
            if matches!(n.ty.as_str(), "string" | "raw_string" | "word" | "number" | "concatenation" | "variable_name") {
                let r: String = n.text.chars().filter(|c| !matches!(c, '\'' | '"' | '\\')).collect();
                if let Some(c) = re_decl_assign_eq().captures(&r) {
                    An::taint(t, c.get(1).unwrap().as_str());
                } else if let Some(s) = r.find('=') {
                    if s > 0 && r[..s].contains('$') {
                        for o in t.keys() {
                            An::taint(t, &o);
                        }
                    }
                }
            }
        }
    }
    for n in &e.children {
        pe_walk(n, t, decl_prefix_unset, divergent);
    }
}

lre!(re_ve_split, r"^([A-Za-z_][A-Za-z0-9_]*)([\s\S]*)$", "");
lre!(re_ve_tail, r"^[\[?]", "");
lre!(re_read_p, r"^-[-pvV]*$", "");
lre!(re_m_flag, r"^[+-].*m", "");
lre!(re_popd_n, r"^\+0*[1-9]", "");
lre!(re_popd_z, r"^-0+$", "");
lre!(re_decl_flag_xr, r"^-[A-Za-z]*[xr]", "");
lre!(re_decl_word_name, r"^[A-Za-z_]\w*", "");
lre!(re_ps_assign, r"^([A-Za-z_]\w*)(\+?)=([^]*)$", "s");
lre!(re_bracket_star, r"[*?[]", "");
lre!(re_unset_ident, r"^[A-Za-z_][A-Za-z0-9_]*$", "");
const PRINT_ARG_FLAGS: [&str; 5] = ["-f", "-C", "-x", "-X", "-u"];
const READ_PROMPT_FLAGS: [&str; 3] = ["-p", "-t", "-n"];
fn reading_active() -> bool {
    READING.with(|r| r.get() == 1 || r.get() == 2)
}

fn first_name(p: &str) -> Option<String> {
    let (s0, e0) = re_decl_word_name().find_from(p, 0)?;
    if s0 == 0 { Some(p[s0..e0].to_string()) } else { None }
}

impl An {
    fn xt(&self, e: &str, t: &str) -> Option<Tc> {
        if self.divergent {
            None
        } else {
            let mut tc = Tc::new(format!("'{e} {}' has a pattern the shell may expand, so this command can't be checked before it runs", display_placeholders(t))).node("command").divergent();
            tc.keeps_removal_verdict = true;
            Some(tc)
        }
    }

    fn ve(&self, e: Option<&str>, t: Option<&str>, n: bool, r: &OMap, i: &[String]) -> Option<Tc> {
        let e = e?;
        let c = re_ve_split().captures(e)?;
        let s = c.get(1)?.as_str().to_string();
        let o = c.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
        if s.is_empty() || (if n { o.is_empty() } else { !o.is_empty() && !re_ve_tail().is_match(&o) }) {
            return None;
        }
        let a = r.get(&s);
        if !i.contains(&s) && !self.assigned_names.contains(&s) && !self.tracked_vals.has(&s) && (a.is_none() || a.is_some_and(|x| has_placeholder(x))) {
            return None;
        }
        if reading_active() {
            return None;
        }
        let mut u = o.clone();
        let mut d = s.clone();
        if u.starts_with('[') {
            let mut h = 0i64;
            let mut f = u.chars().count();
            for (ci, ch_) in u.chars().enumerate() {
                if ch_ == '[' {
                    h += 1;
                } else if ch_ == ']' {
                    h -= 1;
                    if h == 0 {
                        f = ci + 1;
                        break;
                    }
                }
            }
            d.push_str("[\u{2026}]");
            u = u.chars().skip(f).collect();
        }
        if !u.is_empty() {
            d.push_str(if u.starts_with('?') { "?\u{2026}" } else { "\u{2026}" });
        }
        let shown = display_placeholders(&match t {
            None => d.clone(),
            Some(t) => format!("{t} {d}"),
        });
        let y = format!("In zsh, 'read {shown}' can set {s} differently from bash or leave it unchanged, and this command set or unset {s} earlier, so {s}'s value after the read can't be checked before the command runs");
        Some(Tc::new(y).diff())
    }

    pub fn ps(&mut self, e: &[String], t: &[EnvVar], n: &mut OMap, r: &mut Vec<String>, i: bool, s: bool) -> Res<()> {
        let mut o: Vec<String> = Vec::new();
        let mut a: Vec<String> = Vec::new();
        let mut d: Vec<String> = e.to_vec();
        let mut m = false;
        let mut y: Option<String> = None;
        let mut h: Vec<(String, Option<usize>)> = Vec::new();
        fn u(p: &str, o: &mut Vec<String>, a: &mut Vec<String>, g: bool) {
            if let Some(name) = first_name(p) {
                o.push(name.clone());
                if g {
                    a.push(name);
                }
            }
        }
        // Words consumed from the front, dropped once after the loop.
        let mut k = 0usize;
        loop {
            let Some(p) = d.get(k).cloned() else { break };
            if WRAPPERS.contains(&p.as_str()) {
                if (y.as_deref() == Some("builtin") || y.as_deref() == Some("command")) && p != "builtin" && p != "command" {
                    if p == "noglob" && !m {
                        return Err(Tc::new(format!("'{} noglob' runs the wrapped command on zsh (for 'command', under POSIX_BUILTINS) but not bash \u{2014} cannot statically model whether it executes", y.clone().unwrap())).node("command"));
                    }
                    m = true;
                }
                let mut g = 1;
                while k + g < d.len() && re_read_p().is_match(&d[k + g]) {
                    if re_v_in().is_match(&d[k + g]) || (p == "builtin" && re_p_in().is_match(&d[k + g])) {
                        m = true;
                    }
                    g += 1;
                }
                k = (k + g).min(d.len());
                y = Some(p);
            } else if p == "!" {
                if y.as_deref() == Some("builtin") || y.as_deref() == Some("command") {
                    m = true;
                }
                k += 1;
                y = None;
            } else if re_cmd_assign_head().is_match(&p) {
                if y.as_deref().is_some_and(|yy| PEND.contains(&yy)) {
                    if !(re_plain_env_word().is_match(&p) && !has_placeholder(&p)) && !m {
                        if let Some(x) = self.xt(y.as_deref().unwrap(), &p) {
                            return Err(x);
                        }
                    }
                    m = true;
                }
                let g = o.len();
                u(&p, &mut o, &mut a, true);
                h.push((p.clone(), if o.len() > g { Some(g) } else { None }));
                k += 1;
                y = None;
            } else {
                if y.as_deref().is_some_and(|yy| PEND.contains(&yy)) && !m && p != "[" && re_bracket_star().is_match(&p) {
                    if let Some(g) = self.xt(y.as_deref().unwrap(), &p) {
                        return Err(g);
                    }
                }
                break;
            }
        }
        d.drain(..k);
        let f = d.first().cloned();
        match f.as_deref() {
            None => {
                for p in t {
                    u(&p.name, &mut o, &mut a, true);
                }
            }
            Some(ff) if DECL_NAMES.contains(&ff) => {
                let mut p = false;
                for g in 1..d.len() {
                    let rr = d[g].clone();
                    if !p && rr == "--" {
                        p = true;
                        continue;
                    }
                    if !p && re_m_flag().is_match(&rr) {
                        return Err(Tc::new(format!("'{ff} {rr}' (wrapped form) \u{2014} zsh -m/+m pattern-assigns every matching variable; cannot statically model target set")).node("command"));
                    }
                    if !p && rr.starts_with('-') {
                        continue;
                    }
                    if rr.contains('=') {
                        u(&rr, &mut o, &mut a, true);
                    }
                }
            }
            Some("read") if reading_as_bash() => {}
            Some("read") => {
                let mut p = 1usize;
                let mut g = false;
                let mut rr = false;
                while p < d.len() {
                    let uu = d[p].clone();
                    if !g && uu == "--" {
                        g = true;
                        p += 1;
                        continue;
                    }
                    if !g && uu.starts_with('-') {
                        if READ_ARG_FLAGS.contains(&uu.as_str()) {
                            if READ_PROMPT_FLAGS.contains(&uu.as_str()) {
                                if let Some(k) = self.ve(d.get(p + 1).map(|x| x.as_str()), Some(&uu), false, n, r) {
                                    return Err(k);
                                }
                            }
                            p += 2;
                            continue;
                        }
                        let mut w = false;
                        let uc: Vec<char> = uu.chars().collect();
                        for k in 1..uc.len() {
                            let pc = uc[k];
                            if pc == 'a' || pc == 'A' {
                                let v: Option<String> = if k < uc.len() - 1 { Some(uc[k + 1..].iter().collect()) } else { d.get(p + 1).cloned() };
                                if let Some(v) = v.filter(|v| !v.is_empty()) {
                                    let pre: String = uc[..=k].iter().collect();
                                    if let Some(ae) = self.ve(Some(&v), Some(&pre), true, n, r) {
                                        return Err(ae);
                                    }
                                    u(&v, &mut o, &mut a, true);
                                    rr = true;
                                }
                                w = k == uc.len() - 1;
                                break;
                            }
                            let flag = format!("-{pc}");
                            if READ_ARG_FLAGS.contains(&flag.as_str()) {
                                w = k == uc.len() - 1;
                                if w && READ_PROMPT_FLAGS.contains(&flag.as_str()) {
                                    if let Some(v) = self.ve(d.get(p + 1).map(|x| x.as_str()), Some(&uu), false, n, r) {
                                        return Err(v);
                                    }
                                }
                                break;
                            }
                        }
                        p += if w { 2 } else { 1 };
                        continue;
                    }
                    if let Some(b) = self.ve(Some(&uu), None, true, n, r) {
                        return Err(b);
                    }
                    u(&uu, &mut o, &mut a, true);
                    rr = true;
                    p += 1;
                }
                if !rr {
                    o.push("REPLY".to_string());
                }
            }
            Some("printf") => {
                let mut p = 1;
                while p < d.len() {
                    let g = d[p].clone();
                    if g == "--" || !g.starts_with('-') {
                        break;
                    }
                    if g == "-v" {
                        if let Some(x) = d.get(p + 1).filter(|x| !x.is_empty()) {
                            u(x, &mut o, &mut a, true);
                        }
                        p += 2;
                        continue;
                    }
                    if g.starts_with("-v") {
                        u(&g[2..], &mut o, &mut a, true);
                    }
                    p += 1;
                }
            }
            Some("getopts") => {
                let p = if d.get(1).map(|x| x.as_str()) == Some("--") { 1 } else { 0 };
                if let Some(x) = d.get(2 + p).filter(|x| !x.is_empty()) {
                    u(x, &mut o, &mut a, true);
                }
                o.push("OPTARG".to_string());
                An::taint(n, "OPTIND");
            }
            Some("wait") => {
                let mut p = 1;
                while p < d.len() {
                    let g = d[p].clone();
                    if g == "--" || !g.starts_with('-') {
                        break;
                    }
                    let gc: Vec<char> = g.chars().collect();
                    for rr in 1..gc.len() {
                        if gc[rr] == 'p' {
                            if rr < gc.len() - 1 {
                                let rest: String = gc[rr + 1..].iter().collect();
                                u(&rest, &mut o, &mut a, true);
                            } else if let Some(x) = d.get(p + 1).filter(|x| !x.is_empty()) {
                                u(x, &mut o, &mut a, true);
                                p += 1;
                            }
                            break;
                        }
                    }
                    p += 1;
                }
            }
            Some(ff) if !m && (ff == "unset" || ff == "unsetenv") => {
                let mut p = false;
                let mut g = false;
                for rr in 1..d.len() {
                    let uu = d[rr].clone();
                    if uu.starts_with('-') {
                        if g {
                            return Err(Tc::new(format!("'unset \u{2026} {uu}' (wrapped form) \u{2014} flag after name; getopt stops at first non-option")).node("command"));
                        }
                        if uu != "-f" && uu != "-v" {
                            return Err(Tc::new(format!("'unset {uu}' (wrapped form) \u{2014} flag other than -f/-v (zsh -m pattern-unset, bash -n nameref) cannot be statically modelled")).node("command"));
                        }
                        if uu == "-f" {
                            p = true;
                        }
                        continue;
                    }
                    g = true;
                    if !re_unset_ident().is_match(&uu) {
                        return Err(Tc::new(format!("'unset {uu}' (wrapped form) \u{2014} non-identifier operand may pathname-expand; cannot statically know which var is unset")).node("command"));
                    }
                    if p || ff == "unsetenv" {
                        if let Some(b) = self.ut(n.get(&uu), &format!("'{uu}' no longer has a statically known value at this unset (wrapped form) \u{2014} cannot verify what the command leaves behind"), "command") {
                            return Err(b);
                        }
                        continue;
                    }
                    if writes_unsafe(&uu) {
                        return Err(Tc::new(format!("'unset' targets shell variable {uu} (exec-influencing / integer-attr / IFS / PS4)")).node("command"));
                    }
                    if s {
                        if let Some(b) = self.ee(format!("'unset {uu}' is in a command carrying an expansion that can fail at runtime \u{2014} whether the name is cleared cannot be statically verified")) {
                            return Err(b);
                        }
                    }
                    self.ft(n, &uu, i);
                }
            }
            Some("print") => {
                let mut p = 1;
                while p < d.len() {
                    let g = d[p].clone();
                    if g == "--" || g == "-" || !g.starts_with('-') {
                        break;
                    }
                    let mut rr = false;
                    let gc: Vec<char> = g.chars().collect();
                    for k in 1..gc.len() {
                        let b = gc[k];
                        if b == 'v' {
                            let w: Option<String> = if k < gc.len() - 1 { Some(gc[k + 1..].iter().collect()) } else { d.get(p + 1).cloned() };
                            if let Some(w) = w.filter(|w| !w.is_empty()) {
                                u(&w, &mut o, &mut a, true);
                            }
                            rr = k == gc.len() - 1;
                            break;
                        }
                        if PRINT_ARG_FLAGS.contains(&format!("-{b}").as_str()) {
                            rr = k == gc.len() - 1;
                            break;
                        }
                    }
                    if rr {
                        p += 1;
                    }
                    p += 1;
                }
            }
            Some("set") => {
                let mut p = 1;
                while p < d.len() {
                    let g = d[p].clone();
                    if g == "--" || !re_flag_head().is_match(&g) {
                        break;
                    }
                    let gc: Vec<char> = g.chars().collect();
                    let rr = gc.iter().skip(1).position(|&c| c == 'A').map(|k| k + 1);
                    let Some(rr) = rr else {
                        if g.ends_with('o') {
                            p += 1;
                        }
                        p += 1;
                        continue;
                    };
                    if rr < gc.len() - 1 {
                        let rest: String = gc[rr + 1..].iter().collect();
                        u(&rest, &mut o, &mut a, true);
                    } else if let Some(x) = d.get(p + 1).filter(|x| !x.is_empty()) {
                        u(x, &mut o, &mut a, true);
                    }
                    break;
                }
            }
            Some("mapfile") | Some("readarray") => {
                let mut p = false;
                let mut g = 1;
                while g < d.len() {
                    let rr = d[g].clone();
                    if rr.starts_with('-') {
                        if re_read_opts().is_match(&rr) {
                            g += 1;
                        }
                        g += 1;
                        continue;
                    }
                    u(&rr, &mut o, &mut a, true);
                    p = true;
                    g += 1;
                }
                if !p {
                    o.push("MAPFILE".to_string());
                }
            }
            Some(ff) if !m && matches!(ff, "cd" | "chdir" | "pushd" | "popd") => {
                let mut p = false;
                if ff == "pushd" || ff == "popd" {
                    for g in 1..d.len() {
                        let rr = &d[g];
                        if rr == "--" {
                            break;
                        }
                        if flag_has(rr, "n") {
                            p = true;
                            break;
                        }
                        if ff == "popd" && (re_popd_n().is_match(rr) || re_popd_z().is_match(rr)) {
                            p = true;
                            break;
                        }
                    }
                }
                if !p {
                    An::taint(n, "PWD");
                    An::taint(n, "OLDPWD");
                }
                if ff == "pushd" || ff == "popd" {
                    An::taint(n, "DIRSTACK");
                    An::taint(n, "dirstack");
                }
            }
            _ => {}
        }
        let c = if f.as_deref().is_some_and(|ff| DECL_NAMES_EXT.contains(&ff)) { t.len() + h.len() } else { 0 };
        let x = self.decl_count;
        self.decl_count += c;
        if c > 0 && self.decl_prefix.is_none() {
            let ff = f.as_deref().unwrap_or("");
            let p = ff == "export" || ff == "readonly" || d.iter().any(|rr| re_decl_flag_xr().is_match(rr));
            let mut g: HashSet<String> = HashSet::new();
            if p {
                for rr in d.iter().skip(1) {
                    if let Some(nm) = first_name(rr) {
                        g.insert(nm);
                    }
                }
            }
            let mut xs = self.decl_exports.take().unwrap_or_default();
            xs.extend(t.iter().map(|rr| g.contains(&rr.name)));
            xs.extend(h.iter().map(|(word, _)| g.contains(&first_name(word).unwrap_or_default())));
            self.decl_exports = Some(xs);
        }
        if c > 0 && self.decl_prefix.is_some() {
            let ff = f.clone().unwrap_or_default();
            let p = Tc::new(format!("A variable set in front of {ff} in this command can't be checked before it runs"));
            let mut g: Vec<EnvVar> = t.to_vec();
            for (word, _) in &h {
                let Some(cap) = re_ps_assign().captures(word) else { return Err(p) };
                let b = cap.get(1).map(|x| x.as_str()).unwrap_or("").to_string();
                let w = cap.get(2).map(|x| x.as_str()).unwrap_or("");
                let k = cap.get(3).map(|x| x.as_str()).unwrap_or("").to_string();
                g.push(EnvVar { name: b, value: k, is_append: w == "+" });
            }
            let prefix = self.decl_prefix.clone().unwrap();
            if prefix.len() < x + g.len() || (!h.is_empty() && g.len() > 1) {
                return Err(p);
            }
            for rr in (0..h.len()).rev() {
                if let Some(tg) = h[rr].1 {
                    if tg < o.len() {
                        o.remove(tg);
                    }
                }
            }
            for (rr, ev) in g.iter().enumerate() {
                if prefix[x + rr] != true {
                    continue;
                }
                let b = if ev.is_append { n.get(&ev.name).cloned() } else { Some(String::new()) };
                let w = b.as_ref().map(|bb| self.ke(bb));
                if has_placeholder(&ev.value) || writes_unsafe(&ev.name) {
                    return Err(p);
                }
                let Some(w) = w else { return Err(p) };
                if has_placeholder(&w) {
                    let mut pp = p.clone();
                    if !self.divergent && b.as_ref().is_some_and(|bb| bb.contains(UNCERTAIN)) {
                        pp.divergent_shape = true;
                    }
                    return Err(pp);
                }
                if s {
                    if let Some(pe) = self.ee(format!("'{}' is appended to by a command carrying an expansion that can fail at runtime \u{2014} whether the append happens cannot be statically verified", ev.name)) {
                        return Err(pe);
                    }
                }
                let b0 = b.unwrap_or_default();
                let k = format!("{}{}{}", if w == b0 { String::new() } else { An::re_prefix() }, w, ev.value);
                n.set(&ev.name, k);
                self.tracked_vals.set(&ev.name, format!("{}{}", w, ev.value));
            }
        }
        if let Some(ff) = f.as_deref() {
            if !t.is_empty() && !(c > 0 && self.decl_prefix.is_some()) && NO_VAR_CMDS.contains(&ff) {
                for p in t {
                    u(&p.name, &mut o, &mut a, true);
                }
            }
        }
        for p in &o {
            if writes_unsafe(p) {
                let who = f.clone().or_else(|| t.first().map(|x| x.name.clone())).unwrap_or_default();
                return Err(Tc::new(format!("'{who}' writes shell variable {p} (exec-influencing / integer-attr / IFS) \u{2014} value cannot be statically verified")).node("command"));
            }
            An::taint(n, p);
        }
        r.extend(a);
        Ok(())
    }
}

lre!(re_qt_assign, r"^([A-Za-z_]\w*)(?:\[[\s\S]*?\])?(\+?)=([\s\S]*)$", "");
lre!(re_qt_sub, r"^([A-Za-z_]\w*)\[", "");
lre!(re_other_elem, r"^\w+\[[1-9]\d*\]", "");
lre!(re_cn_head, r"^(?:time|coproc|!|-p|--)$", "");
lre!(re_cbi, r#"^"(?:\$PWD|\$\(pwd\))(/[^"$`\\\n]*)"$"#, "");
lre!(re_shell_special, r#"["'\\ \t\n$`;|&<>(){}#]"#, "");
lre!(re_dollar_name, r"\$[A-Za-z_]", "");

fn tilde_var(e: &str) -> Option<&'static str> {
    if e == "~" || e.starts_with("~/") {
        return Some("HOME");
    }
    if e == "~+" || e.starts_with("~+/") {
        return Some("PWD");
    }
    if e == "~-" || e.starts_with("~-/") {
        return Some("OLDPWD");
    }
    None
}

fn references_var(e: &Node, t: &HashSet<String>) -> Option<String> {
    let n = e.ty == "variable_assignment";
    for r in &e.children {
        if r.ty == "variable_name" {
            if n {
                continue;
            }
            if t.contains(&r.text) {
                return Some(r.text.clone());
            }
        }
        if r.ty == "word" {
            if let Some(s) = tilde_var(&r.text) {
                if t.contains(s) {
                    return Some(s.to_string());
                }
            }
        }
        if let Some(i) = references_var(r, t) {
            return Some(i);
        }
    }
    None
}

impl An {
    #[allow(clippy::too_many_arguments)]
    fn cn_redirects(&mut self, e: &[N], argv: &[String], env_vars: &[EnvVar], words: Option<&[N]>, cmd_index: Option<usize>, n: &mut Vec<Redirect>, r: &mut Vec<Cmd>, i: &OMap, s: &mut Vec<String>) -> Res<()> {
        #[derive(Clone)]
        struct Ent {
            name: String,
            value: String,
            is_append: bool,
            word: Option<N>,
            other: bool,
        }
        let mut o: Vec<Ent> = env_vars.iter().map(|v| Ent { name: v.name.clone(), value: v.value.clone(), is_append: v.is_append, word: None, other: false }).collect();
        let mut u = false;
        for (c, x) in argv.iter().enumerate() {
            let caps = re_qt_assign().captures(x);
            let sub = re_qt_sub().captures(x);
            if let Some(cp) = caps.as_ref() {
                o.push(Ent {
                    name: cp.get(1).unwrap().as_str().to_string(),
                    value: cp.get(3).unwrap().as_str().to_string(),
                    is_append: cp.get(2).map(|m| m.as_str()) == Some("+"),
                    word: words.and_then(|w| w.get(c).cloned()),
                    other: re_other_elem().is_match(x),
                });
            } else if let Some(cp) = sub {
                o.push(Ent { name: cp.get(1).unwrap().as_str().to_string(), value: TRACKED.to_string(), is_append: false, word: None, other: false });
                u = true;
            } else if !u && (o.len() > env_vars.len() || !re_cn_head().is_match(x)) {
                return Ok(());
            }
        }
        let d: HashSet<String> = o.iter().map(|c| c.name.clone()).collect();
        let m: Vec<N> = e.iter().filter(|c| (c.ty == "file_redirect" || c.ty == "herestring_redirect") && references_var(c, &d).is_some()).cloned().collect();
        if m.is_empty() {
            return Ok(());
        }
        if let Some(mut y) = self.ee("A redirect in this command may read a variable the same command sets, and shells can differ on which value it gets") {
            y.keeps_removal_verdict = true;
            return Err(y);
        }
        let mut h = i.clone();
        let mut f: HashSet<String> = HashSet::new();
        for ent in &o {
            let mut _v: Option<String> = Some(ent.value.clone());
            if let Some(g) = &ent.word {
                if references_var(g, &f).is_some() {
                    let mut w: Vec<Cmd> = Vec::new();
                    let k = if self.spend(g.text.chars().count()) { self.b(g, &mut w, &mut h, s).ok() } else { None };
                    _v = k.and_then(|k| re_qt_assign().captures(&k).and_then(|c| c.get(3).map(|x| x.as_str().to_string())));
                    if _v.is_some() {
                        let p = cmd_index.unwrap_or(r.len()).min(r.len());
                        for (k2, wc) in w.into_iter().enumerate() {
                            r.insert(p + k2, wc);
                        }
                    }
                }
            }
            if ent.other {
                continue;
            }
            let b = if ent.is_append { h.get(&ent.name).cloned() } else { Some(String::new()) };
            match (b, &_v) {
                (Some(b), Some(v)) => h.set(&ent.name, format!("{b}{v}")),
                _ => An::taint(&mut h, &ent.name),
            }
            f.insert(ent.name.clone());
        }
        for c in &m {
            if !self.spend(c.text.chars().count()) {
                continue;
            }
            let x = r.len();
            if c.ty == "file_redirect" {
                if let Ok(g) = self.we_redirect(c, r, &mut h, s) {
                    r.truncate(x);
                    n.push(g);
                } else {
                    r.truncate(x);
                }
                continue;
            }
            if self.on_herestring(c, r, &mut h, s).is_err() {
                r.truncate(x);
            }
        }
        Ok(())
    }

    pub fn ms(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>) -> Res<Cmd> {
        let i = self.m_count;
        let s = self.g_count;
        let o = t.len();
        let mut a: Vec<String> = Vec::new();
        let mut u: Vec<N> = Vec::new();
        let mut d: Vec<bool> = Vec::new();
        let mut y: Vec<EnvVar> = Vec::new();
        let mut h: Vec<Redirect> = Vec::new();
        let f: Option<OMap> = if e.children.iter().any(|b| REDIRECT_NODES.contains(&b.ty.as_str())) { Some(n.clone()) } else { None };
        let mut c = 0usize;
        let mut x = false;
        for b in &e.children {
            let w = has_arithmetic(b);
            x = x || w;
            match b.ty.as_str() {
                "variable_assignment" => {
                    if !y.is_empty() {
                        let names: HashSet<String> = y.iter().map(|v| v.name.clone()).collect();
                        if let Some(p) = references_var(b, &names) {
                            return Err(Tc::new(format!("Env-prefix value references `${p}` assigned by an earlier env-prefix in the same command \u{2014} runtime sees the earlier assignment, static analysis does not")).node("variable_assignment"));
                        }
                    }
                    let k = self.mt(b, t, n, r)?;
                    if integer_attr_unsafe(&k.name, &k.value) {
                        return Err(Tc::new(format!("{} has integer attribute \u{2014} env-prefix arith-evals value, which can execute subscript command substitution or abort/diverge at runtime", k.name)).node("variable_assignment"));
                    }
                    y.push(EnvVar { name: k.name, value: k.value, is_append: k.is_append });
                    if w {
                        c = y.len() - 1;
                    }
                }
                "command_name" => {
                    let k = b.children.first().cloned().unwrap_or_else(|| b.clone());
                    let p = self.b(&k, t, n, r)?;
                    a.push(p);
                    d.push(has_unquoted_glob(&k.text) || word_may_glob(&k));
                    u.push(k);
                }
                "word" | "number" | "raw_string" | "string" | "concatenation" | "arithmetic_expansion" => {
                    let k = self.b(b, t, n, r)?;
                    if re_opt_nl().is_match(&k) && has_placeholder(&k) {
                        return Err(Tc::new("Argument starting with `-` contains runtime-determined content").node(b.ty.clone()));
                    }
                    a.push(k);
                    u.push(b.clone());
                    d.push(has_unquoted_glob(&b.text) || word_may_glob(b));
                }
                "simple_expansion" => {
                    self.m_count += 1;
                    let k = self.we(b, n, false)?;
                    a.push(k);
                    u.push(b.clone());
                    d.push(true);
                }
                "file_redirect" => {
                    if let Some(k) = y.first().map(|v| v.name.clone()) {
                        if w {
                            if let Some(v) = self.oe(&k) {
                                return Err(v);
                            }
                        }
                    }
                    let p = self.we_redirect(b, t, n, r)?;
                    h.push(p);
                }
                "herestring_redirect" => {
                    self.m_count += 1;
                    if let Some(k) = y.first().map(|v| v.name.clone()) {
                        if w {
                            if let Some(v) = self.oe(&k) {
                                return Err(v);
                            }
                        }
                    }
                    self.on_herestring(b, t, n, r)?;
                }
                _ => return Err(node_tc(b)),
            }
        }
        if let Some(f_) = &f {
            let words = if self.divergent { Some(u.as_slice()) } else { None };
            let argv = a.clone();
            let envs = y.clone();
            self.cn_redirects(&e.children, &argv, &envs, words, None, &mut h, t, n, r)?;
            let _ = f_;
        }
        if c > 0 {
            if let Some(p) = y.first().map(|v| v.name.clone()) {
                if let Some(b) = self.oe(&p) {
                    return Err(b);
                }
            }
        }
        self.ps(&a, &y, n, r, o > 0, x)?;
        if let Some(f_) = &f {
            let f_ = f_.clone();
            self.merge_conditional(n, &f_);
        }
        let g = |b: &str, w: usize| -> String {
            if b.is_empty() || re_shell_special().is_match(b) || (w == 0 && b.contains('=')) {
                format!("'{}'", b.replace('\'', "'\\''"))
            } else {
                b.to_string()
            }
        };
        let text = if re_dollar_name().is_match(&e.text) || e.text.contains('\n') {
            let mut parts: Vec<String> = y.iter().map(|b| format!("{}{}={}", b.name, if b.is_append { "+" } else { "" }, g(&b.value, 1))).collect();
            parts.extend(a.iter().enumerate().map(|(w, b)| g(b, w)));
            parts.join(" ")
        } else {
            e.text.clone()
        };
        let _ = &t;
        Ok(Cmd {
            argv: a,
            env_vars: y,
            redirects: h,
            text,
            has_unquoted_glob: has_unquoted_glob(&e.text),
            argv_source_literal: Some(self.m_count == i),
            carve_out_may_desync_quote_scan: self.g_count != s,
            argv_unquoted_glob: Some(d),
            ..Default::default()
        })
    }
}

impl An {
    pub fn rs(&mut self, e: &N, t: &mut Vec<Cmd>, n: &mut OMap, r: &mut Vec<String>, i: bool, s: bool) -> Res<()> {
        let mut o: Vec<Redirect> = Vec::new();
        let mut a: Option<N> = None;
        let mut u: Vec<N> = Vec::new();
        let mut d: Vec<N> = Vec::new();
        for p in &e.children {
            if p.ty == "file_redirect" {
                u.push(p.clone());
            } else if p.ty == "heredoc_redirect" {
                d.push(p.clone());
            } else if STATEMENT_KINDS.contains(&p.ty.as_str()) {
                if p.ty == "list" || p.ty == "negated_command" {
                    if let Some(g) = An::trailing_other(p) {
                        return Err(node_tc(&g));
                    }
                }
                a = Some(p.clone());
            } else {
                return Err(node_tc(p));
            }
        }
        let Some(a) = a else {
            for p in &u {
                let g = self.we_redirect(p, t, n, r)?;
                o.push(g);
            }
            for p in &d {
                let nn = n.clone();
                if let Some(g) = heredoc_check(p, Some((self, &nn)), None) {
                    return Err(g);
                }
            }
            t.push(Cmd { text: e.text.clone(), has_unquoted_glob: has_unquoted_glob(&e.text), redirects: o, ..Default::default() });
            return Ok(());
        };
        let m = t.len();
        let y: Option<N> = if self.plain_unquoted_heredocs && i && a.ty == "command" && u.is_empty() && d.len() == 1 {
            d[0].children.iter().find(|p| p.ty == "pipeline").cloned()
        } else {
            None
        };
        let mut h: Option<OMap> = None;
        let mut f = false;
        if a.ty == "list" {
            let p = &a.children;
            if p.len() == 3 && p[1].ty == "&&" {
                self.i(&p[0], t, n, r, false, s)?;
                h = Some(n.clone());
                f = true;
                self.i(&p[2], t, n, r, false, s)?;
            } else {
                self.i(&a, t, n, r, false, s)?;
            }
        } else if container_type(&a.ty) {
            self.i(&a, t, n, r, false, s)?;
        } else {
            h = Some(n.clone());
            f = true;
            if y.is_some() {
                let mut nn = n.clone();
                self.i(&a, t, &mut nn, r, false, s && y.is_none())?;
            } else {
                self.i(&a, t, n, r, false, s && y.is_none())?;
            }
        }
        if f {
            let hh = h.clone().unwrap();
            self.merge_conditional(n, &hh);
        }
        let mut hmap: OMap = if f { h.clone().unwrap() } else { n.clone() };
        let c_idx = if t.len() > m { Some(t.len() - 1) } else { None };
        let x = c_idx.and_then(|ci| t[ci].env_vars.first().map(|v| v.name.clone()));
        if let Some(x) = &x {
            if u.iter().any(|p| has_arithmetic(p)) {
                if let Some(p) = self.oe(x) {
                    return Err(p);
                }
            }
        }
        for p in &u {
            let g = self.we_redirect(p, t, &mut hmap, r)?;
            o.push(g);
        }
        if let Some(ci) = c_idx {
            let (argv, envs) = (t[ci].argv.clone(), t[ci].env_vars.clone());
            self.cn_redirects(&u, &argv, &envs, None, Some(ci), &mut o, t, &hmap, r)?;
        }
        for p in &d {
            let hm = hmap.clone();
            if let Some(g) = heredoc_check(p, Some((self, &hm)), y.as_ref()) {
                return Err(g);
            }
        }
        if let Some(y) = &y {
            self.i(y, t, n, r, false, false)?;
        }
        if !d.is_empty() {
            for p in m..t.len() {
                t[p].argv_source_literal = Some(false);
            }
        }
        if !o.is_empty() {
            if t.len() > m {
                let last = t.len() - 1;
                t[last].redirects.extend(o);
            } else {
                t.push(Cmd { text: e.text.clone(), has_unquoted_glob: has_unquoted_glob(&e.text), redirects: o, ..Default::default() });
            }
        }
        Ok(())
    }
}

lre!(re_stat_flag, r"^-[gnNolLtTrs]*[AH]", "");

fn stat_store_flag(e: &str, t: &[String]) -> Option<String> {
    if e == "stat" && t.iter().any(|n| re_stat_flag().is_match(n)) {
        Some("'stat' with -A or -H \u{2014} zsh's stat builtin stores its result in the variable that option names, so a tracked value cannot be statically verified".to_string())
    } else {
        None
    }
}

pub enum Parsed {
    Abort,
    Tree(N),
}

pub fn parse_command(e: &str) -> Parsed {
    if e.encode_utf16().nth(10_000).is_some() {
        return Parsed::Abort;
    }
    match parser::parse(e).root {
        Some(r) => Parsed::Tree(r),
        None => Parsed::Abort,
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Opts {
    pub plain_unquoted_heredocs: bool,
    pub declaration_prefix: Option<Vec<bool>>,
    pub reads_divergent_shapes: bool,
    pub unset_pid_empty: bool,
    pub passes_escaped_blanks: bool,
}

impl An {
    fn yr(&mut self, e: &N) -> Outcome {
        if let Some(t) = same_line_statements(e) {
            return Outcome::Complex(t);
        }
        let mut n: Vec<Cmd> = Vec::new();
        let mut r = OMap::default();
        let mut i: Vec<String> = Vec::new();
        if let Err(s) = self.i(e, &mut n, &mut r, &mut i, false, true) {
            return Outcome::Complex(s);
        }
        let o = has_type(e, "for_statement") || has_type(e, "while_statement");
        let a: Option<usize> = if o { None } else { n.len().checked_sub(1) };
        if !self.divergent {
            for (idx, u) in n.iter().enumerate() {
                let d = u.argv.first().cloned().unwrap_or_default();
                let m: Vec<String> = u.argv.iter().skip(1).cloned().collect();
                let y = stat_store_flag(&d, &m).or_else(|| if Some(idx) == a { None } else { declaration_context(&d, &m) });
                if let Some(y) = y {
                    let mut tc = Tc::new(y).divergent();
                    if u.argv_unquoted_glob.is_none() {
                        tc.node_type = Some("declaration_command".into());
                    }
                    return Outcome::Complex(tc);
                }
            }
        }
        Outcome::Simple(Simple { commands: n, bare_assignment_names: i, has_loop: o, ..Default::default() })
    }
}

pub fn gt(e: &str, t: &Parsed, opts: &Opts, pass: &str) -> Outcome {
    let tc = |r: &str| Outcome::Complex(Tc::new(r).diff());
    if lone_surrogate(e) {
        return tc("Contains lone surrogate");
    }
    if re_bgt().is_match(e) {
        return tc("Contains control characters");
    }
    if re_kit().is_match(e) {
        return tc("Contains Unicode whitespace");
    }
    if re_mr().is_match(e) && (if opts.passes_escaped_blanks { re_nsr() } else { re_dr() }).is_match(e) {
        return tc("Contains backslash-escaped whitespace");
    }
    if re_afs().is_match(e) {
        return tc("Contains zsh ~[ dynamic directory syntax");
    }
    if re_lfs().is_match(e) {
        return tc("Contains zsh =cmd equals expansion");
    }
    if re_hbi().is_match(e) {
        return tc("Contains zsh <N-M> numeric-range glob");
    }
    if re_wr().is_match(&mask_quoted_braces(e)) {
        return tc("Contains brace with quote character (expansion obfuscation)");
    }
    if e.trim().is_empty() {
        return Outcome::Simple(Simple::default());
    }
    let root = match t {
        Parsed::Abort => return Outcome::Complex(Tc::new("Parser aborted (timeout, resource limit, or over-length)").node("PARSE_ABORT")),
        Parsed::Tree(r) => r,
    };
    for s in ["backtick_body_empty", "backtick_body_overrun", "backtick_escape_unsupported"] {
        if has_type(root, s) {
            let reason = if s == "backtick_body_empty" {
                "empty backtick substitution \u{2014} bash joins the surrounding words, so the parsed command boundaries cannot be trusted".to_string()
            } else {
                format!("backtick substitution scan could not be trusted ({s}) \u{2014} the parsed bytes may differ from what bash executes")
            };
            return Outcome::Complex(Tc::new(reason).diff());
        }
    }
    let d = e.as_bytes();
    if let Some(s) = glued_paren_scan(root, d, 0) {
        return Outcome::Complex(s);
    }
    if let Some(s) = declaration_scan(root) {
        return Outcome::Complex(s);
    }
    let m = |s: u8| matches!(s, 32 | 9 | 10 | 13 | 59 | 38);
    let y = |s: usize, te: usize| -> usize {
        let mut h = s;
        while h < te {
            let at = d.get(h).copied().unwrap_or(0);
            if m(at) {
                h += 1;
            } else if at == 92 && (d.get(h + 1) == Some(&10) || (d.get(h + 1) == Some(&13) && d.get(h + 2) == Some(&10))) {
                h += if d.get(h + 1) == Some(&13) { 3 } else { 2 };
            } else {
                break;
            }
        }
        h
    };
    let mut h: Vec<(usize, usize)> = root.children.iter().map(|s| (s.start, s.end)).collect();
    h.sort_by_key(|x| x.0);
    let mut f = 0usize;
    for (s, te) in h {
        if y(f, s) < s {
            return Outcome::Complex(Tc::new("Parser skipped input between top-level statements"));
        }
        if te > f {
            f = te;
        }
    }
    if y(f, d.len()) < d.len() {
        return Outcome::Complex(Tc::new("Parser did not consume trailing input"));
    }
    if let Some(s) = fd_variable_redirect(root, d) {
        return Outcome::Complex(Tc::new(format!("Redirect uses {} fd-variable assignment \u{2014} modifies shell variable as side effect", fd_variable_label(&s))));
    }
    if let Some(s) = redirect_scan(root) {
        return Outcome::Complex(s);
    }
    if !opts.reads_divergent_shapes {
        if let Some(c) = parse_error_scan(root) {
            let mut tc = Tc::new(c).node("ERROR").diff();
            tc.divergent_shape = true;
            return Outcome::Complex(tc);
        }
    }
    let mut an = An::new(opts.plain_unquoted_heredocs, opts.reads_divergent_shapes, opts.declaration_prefix.clone(), opts.unset_pid_empty, pass == "later", e.chars().count());
    let mut out = an.yr(root);
    if let Outcome::Simple(s) = &mut out {
        if an.uses_assigned {
            s.uses_assigned_value = true;
        }
        if an.for_word_network {
            s.for_word_may_reach_network = true;
        }
        if an.reads_unset_pid {
            s.reads_unset_pid = true;
        }
    }
    if an.k_flag && matches!(out, Outcome::Simple(_)) {
        out = Outcome::Complex(Tc::new("A variable set in front of a declaration inside a branch or loop can't be checked before it runs"));
    }
    if opts.declaration_prefix.is_none() {
        if let (Some(x), Outcome::Simple(s)) = (an.decl_exports.clone(), &mut out) {
            s.declaration_prefixes = Some(x.len());
            s.declaration_prefix_bash_keeps = Some(x);
        }
    }
    if let Some(r) = &opts.declaration_prefix {
        if matches!(out, Outcome::Simple(_)) && an.decl_count != r.len() {
            out = Outcome::Complex(Tc::new("The variables set in front of declarations in this command can't be checked before it runs"));
        }
    }
    if an.uncertain_write {
        if let Outcome::Simple(s) = &mut out {
            s.uncertain_write = true;
        }
    }
    if let Outcome::Complex(tc) = &mut out {
        if tc.node_type.as_deref() != Some("ERROR") && (error_non_ascii(root) || hash_expansion_non_ascii(root)) {
            tc.node_type = Some("ERROR".into());
        }
    }
    out
}

fn lone_surrogate(e: &str) -> bool {
    super::wtf::has_lone_surrogate(e)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub ok: bool,
    pub reason: String,
    pub kind: Option<&'static str>,
}

fn bad(reason: impl Into<String>) -> Check {
    Check { ok: false, reason: reason.into(), kind: None }
}

pub fn base_name(e: &str) -> String {
    let after = match e.rfind(['\\', '/']) {
        Some(i) => &e[i + 1..],
        None => e,
    };
    let lower = after.to_lowercase();
    if lower.ends_with(".exe") { after[..after.len() - 4].to_string() } else { after.to_string() }
}

lre!(re_proc_word, r"^[\w./~+-]+$", "");
lre!(re_timeout_kv, r"^--(?:kill-after|signal)=[A-Za-z0-9_.+-]+$", "");
lre!(re_timeout_val, r"^[A-Za-z0-9_.+-]+$", "");
lre!(re_timeout_short, r"^-[ks][A-Za-z0-9_.+-]+$", "");
lre!(re_timeout_dur, r"^\d+(?:\.\d+)?[smhd]?$", "");
lre!(re_nice_n, r"^-?\d+$", "");
lre!(re_nice_dash, r"^-\d+$", "");
lre!(re_nice_exp, r"[$(`]", "");
lre!(re_stdbuf_a, r"^-[ioe]$", "");
lre!(re_stdbuf_b, r"^-[ioe].", "");
lre!(re_stdbuf_c, r"^--(input|output|error)=", "");
lre!(re_ojn, r"^-?(0[xX][0-9a-fA-F]+|[0-9]+#[0-9a-zA-Z]+|[0-9]+)$", "");
lre!(re_on, r"^(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)$", "");
lre!(re_ss_name, r"^[A-Za-z_][A-Za-z0-9_]*\[", "");
lre!(re_sub_name, r"[A-Za-z_][A-Za-z0-9_]*\[", "");
lre!(re_wbi, r"^[+-][-+\w:]*P", "");
lre!(re_jobs_x, r"^[+-].*x", "");
lre!(re_fc_es, r"^[+-].*[es]", "");
lre!(re_compgen, r"^[+-].*[CFW]", "");
lre!(re_jq_system, r"\bsystem\s*\(", "");
lre!(re_jq_include, r"\b(?:include|import)\b", "");
lre!(re_jq_flags, r"^(?:-[A-Za-z]*[fL]|--(?:from-file|rawfile|slurpfile|library-path)(?:$|=))", "");
lre!(re_awk_opt_a, r"^-[bcCghIkMnNOPrsStV]*[fEileDW]", "");
lre!(re_awk_opt_b, r"^--(?:fil|e|i|lo|s|de)", "");
lre!(re_awk_es, r"^(?:-[FvW]$|--(?:fie|a$|as))", "");
lre!(re_find_glob, r"[\[\]*?]", "");
lre!(re_awk_system, r"(?<![A-Za-z_])system[\s\\]*\(", "");
lre!(re_awk_pipe_a, r#"(?:^|[^|])\|&?[^/|%";#{}]*""#, "");
lre!(re_awk_pipe_b, r"(?:^|[^|])\|&?[\s\\]*getline\b", "");
lre!(re_awk_load, r"@[\s\\]*(?:load|include)\b|@[\s\\]*\w+(?:::\w+)?(?:\[[^\]]*\])*[\s\\]*\(", "");
lre!(re_awk_ext, r"(?<![A-Za-z_])extension[\s\\]*\(", "");
lre!(re_awk_inet, r#""/inet[46]?/"#, "");
lre!(re_set_o_norm, r"[_-]", "");
lre!(re_decl_t, r"^[+-].*T", "");
lre!(re_newline_hash_x, r"\n[^\S\n]*#", "");

pub fn awk_program_refusal(e: &str) -> Option<String> {
    if re_awk_system().is_match(e) {
        return Some("awk program contains system() which executes arbitrary commands".into());
    }
    if re_awk_pipe_a().is_match(e) || re_awk_pipe_b().is_match(e) {
        return Some("awk program contains a command pipe (| \"cmd\" or | getline) which executes arbitrary commands".into());
    }
    if re_awk_load().is_match(e) {
        return Some("awk program contains @load/@include or an @indirect call which can execute arbitrary code".into());
    }
    if re_awk_ext().is_match(e) {
        return Some("awk program contains extension() which loads arbitrary native code (legacy gawk)".into());
    }
    if re_awk_inet().is_match(e) {
        return Some("awk program opens a gawk /inet/ network socket which can exfiltrate data".into());
    }
    None
}

const ZSH_FUNC_BUILTINS: [&str; 12] = ["strftime", "pcre_match", "zstat", "zselect", "zgetattr", "zlistattr", "ztie", "zuntie", "syserror", "zsystem", "zftp", "zcurses"];
const ZSH_OPT_BUILTINS: [&str; 6] = ["zformat", "zparseopts", "zstyle", "zregexparse", "getln", "vared"];
const ZSH_BUILTINS: [&str; 26] = [
    "zmodload", "emulate", "sysopen", "sysread", "syswrite", "sysseek", "zpty", "ztcp", "zsocket", "zf_rm", "zf_mv", "zf_ln", "zf_chmod", "zf_chown", "zf_mkdir", "zf_rmdir", "zf_chgrp", "repeat", "foreach", "zcompile",
    "setopt", "unsetopt", "disable", "shopt", "autoload", "functions",
];

fn zsh_builtin(e: &str) -> bool {
    (ZSH_BUILTINS.contains(&e) || ZSH_OPT_BUILTINS.contains(&e) || ZSH_FUNC_BUILTINS.contains(&e)) && true
}

const EVAL_LIKE: [&str; 17] = ["eval", "source", ".", "exec", "nocorrect", "fc", "coproc", "trap", "enable", "mapfile", "readarray", "hash", "bind", "complete", "compgen", "alias", "let"];
const WRAPPER_PROGRAMS: [&str; 12] = ["watch", "ionice", "chrt", "setsid", "taskset", "strace", "ltrace", "script", "flock", "unshare", "nsenter", "sandbox-exec"];
const AWKS: [&str; 4] = ["awk", "gawk", "mawk", "nawk"];
const FIND_EXEC: [&str; 11] = ["-exec", "-execdir", "-ok", "-okdir", "-delete", "-rm", "-fprint", "-fprint0", "-fprintf", "-fls", "-files0-from"];
const FIND_ARG: [&str; 44] = [
    "-name", "-iname", "-path", "-ipath", "-lname", "-ilname", "-regex", "-iregex", "-wholename", "-iwholename", "-samefile", "-newer", "-anewer", "-cnewer", "-mnewer", "-perm", "-user", "-group", "-uid", "-gid", "-size",
    "-type", "-xtype", "-fstype", "-inum", "-links", "-used", "-context", "-amin", "-cmin", "-mmin", "-atime", "-ctime", "-mtime", "-mindepth", "-maxdepth", "-printf", "-regextype", "-D", "-f", "-flags", "-Bnewer", "-Btime",
    "-Bmin",
];
lre!(re_find_newer, r"^-newer[aBcm][aBcmt]$", "");
lre!(re_find_f, r"^-(?:[EHLPXdsx]*D|f|[dsx]*[EHLPX][EHLPXdsx]*f)$", "");
lre!(re_find_xf, r"^-[dsx]+f$", "");
const SET_O_SAFE: [&str; 16] = ["pipefail", "errexit", "nounset", "xtrace", "noglob", "noclobber", "verbose", "monitor", "notify", "vi", "emacs", "errtrace", "functrace", "hashall", "physical", "ignoreeof"];
const SET_SAFE_LETTERS: [char; 13] = ['e', 'u', 'x', 'f', 'C', 'v', 'm', 'b', 'E', 'T', 'h', 'P', 'n'];
const FN_BUILTINS: [&str; 33] = [
    "declare", "typeset", "local", "export", "readonly", "print", "getopts", "set", "zparseopts", "zformat", "zstyle", "strftime", "pcre_match", "zstat", "zselect", "zgetattr", "zlistattr", "ztie", "zuntie", "syserror",
    "zsystem", "zftp", "zcurses", "autoload", "shift", "exit", "return", "break", "continue", "bye", "logout", "vared", "private",
];
pub(crate) fn fn_builtin(e: &str) -> bool {
    FN_BUILTINS.contains(&e) || matches!(e, "getln" | "zregexparse" | "float" | "integer")
}
const NN_BUILTINS: [&str; 8] = ["declare", "typeset", "local", "export", "readonly", "private", "float", "integer"];
const SHELL_KEYWORDS: [&str; 15] = ["if", "then", "elif", "else", "fi", "while", "until", "for", "in", "do", "done", "case", "esac", "function", "select"];

fn find_flag_exec(e: &str) -> bool {
    FIND_EXEC.contains(&e)
}
fn find_flag_arg(e: &str) -> bool {
    FIND_ARG.contains(&e) || e == "-files0-from" || e == "-xattrname" || re_find_newer().is_match(e) || re_find_f().is_match(e)
}

fn flag_set_for(u: &str) -> Option<&'static [&'static str]> {
    match u {
        "test" | "[" | "[[" => Some(&["-v", "-R", "-t"]),
        "printf" => Some(&["-v"]),
        "read" => Some(&["-a"]),
        "unset" => Some(&["-v"]),
        "wait" => Some(&["-p"]),
        _ => None,
    }
}

pub fn check_argv(e: &[Cmd], source_glob_record: bool, has_loop: Option<bool>) -> Check {
    super::jsre::checked(|| check_argv_inner(e, source_glob_record, has_loop))
        .unwrap_or_else(|_| bad(crate::permissions::UNFINISHED_CHECK_MSG))
}

fn check_argv_inner(e: &[Cmd], source_glob_record: bool, has_loop: Option<bool>) -> Check {
    let n = source_glob_record;
    let mut r: Option<Check> = None;
    let count = e.len();
    for (idx, i) in e.iter().enumerate() {
        let mut s: Vec<String> = i.argv.clone();
        let mut o = false;
        loop {
            let h = s.first().map(|x| base_name(x));
            let f: String = match &h {
                Some(h) if matches!(h.as_str(), "time" | "nohup" | "timeout" | "nice" | "stdbuf" | "env" | "command" | "xargs") => h.clone(),
                _ => s.first().cloned().unwrap_or_default(),
            };
            if f == "time" || f == "nohup" {
                s.remove(0);
                if s.first().is_some_and(|x| !re_proc_word().is_match(x)) {
                    return bad(format!("'{f} {}' can't be checked before it runs", s[0]));
                }
            } else if f == "timeout" {
                let mut c = 1;
                while c < s.len() {
                    let x = s[c].clone();
                    if x == "--foreground" || x == "--preserve-status" || x == "--verbose" {
                        c += 1;
                    } else if re_timeout_kv().is_match(&x) {
                        c += 1;
                    } else if (x == "--kill-after" || x == "--signal") && s.get(c + 1).is_some_and(|y| !y.is_empty() && re_timeout_val().is_match(y)) {
                        c += 2;
                    } else if x.starts_with("--") {
                        return bad(format!("'timeout {x}' can't be checked before it runs"));
                    } else if x == "-v" {
                        c += 1;
                    } else if (x == "-k" || x == "-s") && s.get(c + 1).is_some_and(|y| !y.is_empty() && re_timeout_val().is_match(y)) {
                        c += 2;
                    } else if re_timeout_short().is_match(&x) {
                        c += 1;
                    } else if x.starts_with('-') {
                        return bad(format!("'timeout {x}' can't be checked before it runs"));
                    } else {
                        break;
                    }
                }
                match s.get(c) {
                    Some(v) if !v.is_empty() && re_timeout_dur().is_match(v) => {
                        s = s.into_iter().skip(c + 1).collect();
                    }
                    Some(v) if !v.is_empty() => return bad(format!("timeout duration '{v}' can't be checked before it runs")),
                    _ => break,
                }
            } else if f == "nice" {
                if s.get(1).map(|x| x.as_str()) == Some("-n") && s.get(2).is_some_and(|x| !x.is_empty() && re_nice_n().is_match(x)) {
                    s = s.into_iter().skip(3).collect();
                } else if s.get(1).is_some_and(|x| re_nice_dash().is_match(x)) {
                    s = s.into_iter().skip(2).collect();
                } else if s.get(1).is_some_and(|x| !x.is_empty() && (re_nice_exp().is_match(x) || has_placeholder(x))) {
                    return bad(format!("nice argument '{}' contains expansion \u{2014} cannot statically determine wrapped command", s[1]));
                } else {
                    s = s.into_iter().skip(1).collect();
                }
            } else if f == "env" {
                let mut c = 1;
                while c < s.len() {
                    let x = s[c].clone();
                    if x.contains('=') && !x.starts_with('-') {
                        c += 1;
                    } else if x == "-i" || x == "-0" || x == "-v" {
                        c += 1;
                    } else if x == "-u" && s.get(c + 1).is_some() {
                        c += 2;
                    } else if x.starts_with('-') {
                        return bad(format!("'env {x}' can't be checked before it runs"));
                    } else {
                        break;
                    }
                }
                if c < s.len() {
                    s = s.into_iter().skip(c).collect();
                } else {
                    break;
                }
            } else if f == "stdbuf" {
                let mut c = 1;
                while c < s.len() {
                    let x = s[c].clone();
                    if re_stdbuf_a().is_match(&x) && s.get(c + 1).is_some_and(|y| !y.is_empty()) {
                        c += 2;
                    } else if re_stdbuf_b().is_match(&x) {
                        c += 1;
                    } else if re_stdbuf_c().is_match(&x) {
                        c += 1;
                    } else if x.starts_with('-') {
                        return bad(format!("'stdbuf {x}' can't be checked before it runs"));
                    } else {
                        break;
                    }
                }
                if c > 1 && c < s.len() {
                    s = s.into_iter().skip(c).collect();
                } else {
                    break;
                }
            } else if f == "command" {
                let mut c = 1;
                let mut x = false;
                while c < s.len() && s[c].starts_with('-') && s[c] != "--" {
                    let p = s[c].clone();
                    if !re_pv_flag().is_match(&p) {
                        return bad(format!("'command {p}' can't be checked before it runs"));
                    }
                    if p.contains('v') || p.contains('V') {
                        x = true;
                    }
                    c += 1;
                }
                if s.get(c).map(|x| x.as_str()) == Some("--") {
                    c += 1;
                }
                if x || c >= s.len() {
                    break;
                }
                s = s.into_iter().skip(c).collect();
            } else if s.first().map(|x| x.as_str()) == Some("builtin") || s.first().map(|x| x.as_str()) == Some("noglob") {
                let c = if s[0] == "builtin" && s.get(1).map(|x| x.as_str()) == Some("--") { 2 } else { 1 };
                if c < s.len() {
                    s = s.into_iter().skip(c).collect();
                } else {
                    break;
                }
            } else if f == "xargs" {
                if s.len() >= 2 && !s[1].starts_with('-') {
                    s.remove(0);
                    o = true;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        let Some(a) = s.first().cloned() else { continue };
        let u = base_name(&a);
        if a.is_empty() {
            return bad("Empty command name \u{2014} argv[0] may not reflect what bash runs");
        }
        if has_placeholder(&a) {
            return bad("Command name is runtime-determined (placeholder argv[0])");
        }
        if a.starts_with('-') || a.starts_with('|') || a.starts_with('&') {
            return bad("Command appears to be an incomplete fragment");
        }
        let d = flag_set_for(&u);
        let m = u == "test" || u == "[" || u == "[[";
        if let Some(d) = d {
            for h in 1..s.len() {
                let f = s[h].clone();
                let c = s.get(h + 1).cloned();
                if d.contains(&f.as_str()) && c.as_ref().is_some_and(|c| c.contains('[') || has_placeholder(c)) {
                    return bad(format!("'{u} {f}' operand contains array subscript or runtime-determined value \u{2014} bash evaluates $(cmd) in subscripts"));
                }
                if m {
                    if f == "-t" && c.as_ref().is_some_and(|c| !re_ojn().is_match(c)) {
                        return bad(format!("'{u} -t' operand is non-numeric \u{2014} zsh arith-evals identifiers (may run $(cmd))"));
                    }
                    continue;
                }
                let fc: Vec<char> = f.chars().collect();
                if fc.len() > 2 && fc[0] == '-' && fc[1] != '-' && !f.contains('[') {
                    for x in d {
                        if x.chars().count() == 2 && f.contains(x.chars().nth(1).unwrap()) {
                            let p = s.get(h + 1);
                            if p.is_some_and(|p| p.contains('[') || has_placeholder(p)) {
                                return bad(format!("'{u} {x}' (combined in '{f}') operand contains array subscript \u{2014} bash evaluates $(cmd) in subscripts"));
                            }
                        }
                    }
                }
                if fc.len() > 2 && fc[0] == '-' && u != "read" {
                    for x in d {
                        if x.chars().count() != 2 {
                            continue;
                        }
                        let target = x.chars().nth(1).unwrap();
                        let p = fc.iter().skip(1).position(|&c| c == target).map(|k| k + 1);
                        let Some(p) = p else { continue };
                        if p == fc.len() - 1 {
                            continue;
                        }
                        let g: String = fc[p + 1..].iter().collect();
                        if re_sub_name().is_match(&g) || has_placeholder(&g) {
                            return bad(format!("'{u} {x}' (fused in '{f}') operand contains array subscript \u{2014} bash evaluates $(cmd) in subscripts"));
                        }
                    }
                }
            }
        }
        if m {
            for h in 2..s.len() {
                if !matches!(s[h].as_str(), "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge") {
                    continue;
                }
                for f in [s.get(h - 1), s.get(h + 1)].into_iter().flatten() {
                    if f.contains('[') || !re_ojn().is_match(f) {
                        return bad(format!("'{u} ... {} ...' operand is non-numeric \u{2014} `[[` arithmetically evaluates identifiers/subscripts (may run $(cmd))", s[h]));
                    }
                }
            }
        }
        if u == "read" || u == "unset" {
            #[derive(PartialEq, Clone, Copy)]
            enum Pending {
                No,
                Numeric,
                Prompt,
                Str,
            }
            let mut h = Pending::No;
            for f in 1..s.len() {
                let c = s[f].clone();
                if h != Pending::No {
                    let x = h;
                    h = Pending::No;
                    if x == Pending::Numeric && !re_on().is_match(&c) {
                        return bad(format!("'read {}' operand '{c}' is non-numeric \u{2014} zsh arith-evals subscripts/expressions (may run $(cmd))", s[f - 1]));
                    }
                    if x == Pending::Prompt && (re_ss_name().is_match(&c) || (c.starts_with('-') && re_sub_name().is_match(&c)) || c.contains(CMDSUB)) {
                        return bad(format!("'read {}' operand '{c}' is a subscripted NAME, dash-prefixed with a subscript, or runtime-determined \u{2014} zsh -p takes no operand; may arith-eval the subscript and run $(cmd)", s[f - 1]));
                    }
                    continue;
                }
                if c.starts_with('-') {
                    if u == "read" {
                        let numeric = |x: &str| matches!(x, "-t" | "-n" | "-N");
                        if numeric(&c) {
                            h = Pending::Numeric;
                        } else if c == "-p" {
                            h = Pending::Prompt;
                        } else if READ_ARG_FLAGS.contains(&c.as_str()) {
                            h = Pending::Str;
                        } else if c.chars().count() > 2 {
                            let cc: Vec<char> = c.chars().collect();
                            for x in 1..cc.len() {
                                let p = format!("-{}", cc[x]);
                                let g = numeric(&p);
                                if g || READ_ARG_FLAGS.contains(&p.as_str()) {
                                    if x == cc.len() - 1 {
                                        h = if g { Pending::Numeric } else if p == "-p" { Pending::Prompt } else { Pending::Str };
                                    } else if g && !re_on().is_match(&cc[x + 1..].iter().collect::<String>()) {
                                        return bad(format!("'read {p}' (fused in '{c}') operand is non-numeric \u{2014} zsh arith-evals subscripts/expressions (may run $(cmd))"));
                                    } else if p == "-p" {
                                        let rr: String = cc[x + 1..].iter().collect();
                                        if re_sub_name().is_match(&rr) || rr.contains(CMDSUB) {
                                            return bad(format!("'read -p' fused remainder '{rr}' contains a subscripted identifier or cmdsub \u{2014} on zsh (-p is no-arg) this may reach matheval via a following option and run $(cmd)"));
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    continue;
                }
                if c.contains('[') || has_placeholder(&c) {
                    return bad(format!("'{u}' positional NAME '{c}' contains array subscript or runtime-determined value \u{2014} bash evaluates $(cmd) in subscripts"));
                }
            }
        }
        if fn_builtin(&u) {
            let h = matches!(u.as_str(), "declare" | "typeset" | "local");
            let f = h || u == "export" || u == "readonly";
            let c = h || u == "readonly";
            let mut x = false;
            let mut p = false;
            for b in s.iter().skip(1) {
                if c {
                    if re_dash_any_f().is_match(b) {
                        x = true;
                    }
                    if re_dash_any_u().is_match(b) {
                        p = true;
                    }
                    if x && p {
                        return bad(format!("'{u}' with both -f and -u/-U flags (reached as plain command via wrapper/quote) \u{2014} zsh marks a function for autoload (synonym of 'autoload')"));
                    }
                }
                if h && re_t_flag().is_match(b) {
                    return bad(format!("'{u}' with -n/-i/-a/-A/-E/-F/-L/-R/-Z/-l/-u flag (reached as plain command via wrapper/quote) changes assignment eval semantics"));
                }
                if NN_BUILTINS.contains(&u.as_str()) && re_flag_iluefr().is_match(b) {
                    return bad(format!("'{u}' with -i/-E/-F/-L/-R/-Z/-l/-u flag (reached as plain command via wrapper/quote) \u{2014} zsh bin_typeset mathevals, width-truncates, or case-converts the value"));
                }
                if (f || u == "private") && re_m_flag().is_match(b) {
                    return bad(format!("'{u}' with -m/+m flag (reached as plain command via wrapper/quote) \u{2014} zsh pattern-assigns every matching variable"));
                }
                if NN_BUILTINS.contains(&u.as_str()) && re_decl_t().is_match(b) {
                    return bad(format!("'{u} -T' creates a user-defined zsh tied pair \u{2014} tracked literals for its operands are unreliable"));
                }
                let w = b.contains('[') && b.chars().any(|c| c == '$' || c == '`');
                if w || has_placeholder(b) {
                    return bad(if w {
                        format!("'{u}' operand '{}' contains array subscript with expansion \u{2014} shell arith-evals $(cmd) in subscripts", display_placeholders(b))
                    } else {
                        format!("'{u}' operand '{}' is runtime-determined and may carry an array subscript \u{2014} shell arith-evals $(cmd) in subscripts", display_placeholders(b))
                    });
                }
                if (u == "float" || u == "integer") && !re_flag_head().is_match(b) {
                    return bad(format!("zsh '{u}' operand \u{2014} implicit typeset -E/-i arithmetically evaluates the (existing or assigned) value"));
                }
            }
            let g = if f && a == u { declaration_options(&u, &s[1..]) } else { None };
            if let Some(g) = g {
                return bad(g);
            }
            let rr = if a == u && (has_loop != Some(false) || idx != count - 1) { declaration_context(&u, &s[1..]) } else { None };
            if let Some(rr) = rr {
                return bad(rr);
            }
        }
        if u == "printf" {
            for h in 1..s.len() {
                let f = &s[h];
                let c = f.contains('[') && f.chars().any(|c| c == '$' || c == '`');
                if c || has_placeholder(f) {
                    return bad(if c {
                        format!("printf operand '{}' contains array subscript with expansion \u{2014} zsh arith-evals %d/%i operands (may run $(cmd))", display_placeholders(f))
                    } else {
                        format!("printf operand '{}' is runtime-determined and may carry an array subscript \u{2014} zsh arith-evals %d/%i operands (may run $(cmd))", display_placeholders(f))
                    });
                }
            }
        }
        if u == "set" {
            let mut h = 1;
            while h < s.len() {
                let f = s[h].clone();
                if f == "--" {
                    break;
                }
                if !re_flag_head().is_match(&f) {
                    h += 1;
                    continue;
                }
                let fc: Vec<char> = f.chars().collect();
                let mut c = 1;
                while c < fc.len() {
                    let x = fc[c];
                    if x == 'o' {
                        let p: Option<String> = if c < fc.len() - 1 { Some(fc[c + 1..].iter().collect()) } else { s.get(h + 1).cloned() };
                        if let Some(p) = &p {
                            if !p.is_empty() && !SET_O_SAFE.contains(&re_set_o_norm().replace_all(&p.to_lowercase(), "").as_str()) {
                                return bad(format!("'set -o/+o {p}' changes shell parsing/globbing state \u{2014} can enable globsubst/extendedglob and defeat static analysis"));
                            }
                        }
                        if c == fc.len() - 1 {
                            h += 1;
                        }
                        break;
                    }
                    if x == 'A' {
                        break;
                    }
                    if !SET_SAFE_LETTERS.contains(&x) {
                        return bad(format!("'set {}{x}' changes shell option state (allexport/keyword/\u{2026}) \u{2014} defeats static env-var analysis; see SET_O_SAFE_LETTERS", fc[0]));
                    }
                    c += 1;
                }
                h += 1;
            }
        }
        if u == "print" && s.iter().any(|h| re_wbi().is_match(h)) {
            return bad("What 'print -P' expands can't be checked before it runs");
        }
        if u == "jobs" {
            for h in 1..s.len() {
                if re_jobs_x().is_match(&s[h]) {
                    return bad("What 'jobs -x' starts can't be checked before it runs");
                }
            }
        }
        if SHELL_KEYWORDS.contains(&a.as_str()) {
            return bad(format!("Shell keyword '{u}' as command name \u{2014} tree-sitter mis-parse"));
        }
        if o {
            if u == "find" || u == "jq" {
                return bad(format!("What xargs adds to {u} can't be checked before it runs"));
            }
            if AWKS.contains(&u.as_str()) {
                let mut h = false;
                let mut f = 1;
                while f < s.len() {
                    let c = s[f].clone();
                    if c == "--" {
                        h = f + 1 < s.len();
                        break;
                    }
                    if c == "-" || !c.starts_with('-') {
                        h = true;
                        break;
                    }
                    if !c.contains('=') && re_awk_es().is_match(&c) {
                        f += 1;
                    }
                    f += 1;
                }
                if !h {
                    return bad(format!("The program xargs gives {u} can't be checked before it runs"));
                }
            }
        }
        if u == "jq" {
            for h in &s {
                if re_jq_system().is_match(h) {
                    return bad("jq command contains system() function which executes arbitrary commands");
                }
                if re_jq_include().is_match(h) {
                    return bad("jq command contains include/import \u{2014} modules can load arbitrary .jq files via {search:\".\"} and call env or other builtins");
                }
            }
            if s.iter().any(|h| re_jq_flags().is_match(h)) {
                return bad("jq command contains dangerous flags that could execute code or read arbitrary files");
            }
        }
        if AWKS.contains(&u.as_str()) {
            if i.has_unquoted_glob || (n && may_glob(i)) {
                return bad("awk command contains unquoted glob characters \u{2014} could glob-expand to a planted program or flag before awk runs");
            }
            for h in &s {
                if let Some(f) = awk_program_refusal(h) {
                    return bad(f);
                }
                if has_placeholder(h) {
                    return bad("awk is given text that can't be checked before it runs");
                }
            }
            if s.iter().any(|h| re_awk_opt_a().is_match(h) || re_awk_opt_b().is_match(h)) {
                return bad("awk has an option that can't be checked before it runs");
            }
        }
        if u == "find" {
            if i.has_unquoted_glob || (n && may_glob(i)) {
                return bad("find contains unquoted glob characters \u{2014} could glob-expand to a dangerous action before find runs");
            }
            let mut h = false;
            let mut f = 1;
            while f < s.len() {
                let c = s[f].clone();
                let x = h;
                h = false;
                if find_flag_exec(&c) {
                    return bad(format!("find with '{c}' executes commands or modifies files \u{2014} cannot be auto-allowed by a Bash(find:*) prefix rule"));
                }
                if re_find_xf().is_match(&c) {
                    return bad(format!("find option '{c}' is read differently by different versions of find \u{2014} could hide a following action"));
                }
                if !x && re_find_f().is_match(&c) {
                    h = true;
                    f += 1;
                    continue;
                }
                if !x && find_flag_arg(&c) {
                    f += 2;
                    continue;
                }
                if has_placeholder(&c) {
                    return bad("find argument is runtime-determined \u{2014} could resolve to a dangerous action");
                }
                if re_find_glob().is_match(&c) {
                    return bad(format!("find argument '{c}' contains glob characters \u{2014} could glob-expand to a dangerous action"));
                }
                f += 1;
            }
        }
        if zsh_builtin(&a) {
            return bad(format!("Zsh builtin '{u}' can bypass security checks"));
        }
        if let Some(y) = stat_store_flag(&a, &s[1..]) {
            return bad(y);
        }
        if EVAL_LIKE.contains(&a.as_str()) {
            if u == "fc" && !s[1..].iter().any(|h| re_fc_es().is_match(h)) {
            } else if u == "compgen" && !s[1..].iter().any(|h| re_compgen().is_match(h)) {
            } else {
                return bad(format!("'{u}' evaluates arguments as shell code"));
            }
        }
        if WRAPPER_PROGRAMS.contains(&u.as_str()) && s.len() > 1 {
            return bad(format!("What '{u}' starts can't be checked before it runs"));
        }
        for h in &i.argv {
            if h.contains("/proc/") && re_proc_environ().is_match(h) {
                return bad("Accesses /proc/*/environ which may expose secrets");
            }
        }
        for h in &i.redirects {
            if h.target.contains("/proc/") && re_proc_environ().is_match(&h.target) {
                return bad("Accesses /proc/*/environ which may expose secrets");
            }
        }
        for h in &i.argv {
            if h.contains('\n') && re_nl_hash().is_match(h) && r.is_none() {
                r = Some(Check { ok: false, reason: "Newline followed by # inside a quoted argument can hide arguments from path validation".into(), kind: Some("newline-hash") });
            }
        }
        for h in &i.env_vars {
            if h.value.contains('\n') && re_nl_hash().is_match(&h.value) && r.is_none() {
                r = Some(Check { ok: false, reason: "Newline followed by # inside an env var value can hide arguments from path validation".into(), kind: Some("newline-hash") });
            }
        }
        for h in &i.redirects {
            if h.target.contains('\n') && re_nl_hash().is_match(&h.target) && r.is_none() {
                r = Some(Check { ok: false, reason: "Newline followed by # inside a redirect target can hide arguments from path validation".into(), kind: Some("newline-hash") });
            }
        }
    }
    r.unwrap_or(Check { ok: true, reason: String::new(), kind: None })
}

pub fn analyze_with(e: &str, opts: &Opts) -> Outcome {
    let incomplete = || Outcome::Complex(Tc::new(crate::permissions::UNFINISHED_CHECK_MSG));
    if e.len() > ANALYSES_KEPT_MAX_BYTES {
        return super::jsre::checked(|| analyze_uncached(e, opts)).unwrap_or_else(|_| incomplete());
    }
    let reading = READING.with(|r| r.get());
    let ctx = parser::CTX.with(|c| *c.borrow());
    let home = home_dir();
    let hit = ANALYSED.with(|cache| {
        let mut cache = cache.borrow_mut();
        let at = cache.iter().position(|entry| entry.reading == reading && entry.ctx == ctx && entry.src == e && entry.opts == *opts && entry.home == home)?;
        let entry = cache.remove(at)?;
        let out = (entry.outcome.clone(), entry.expansion_limit);
        cache.push_front(entry);
        Some(out)
    });
    if let Some((outcome, expansion_limit)) = hit {
        if expansion_limit {
            EXPANSION_LIMIT.with(|hit| hit.set(true));
        }
        return outcome;
    }
    let previous = EXPANSION_LIMIT.with(|hit| hit.replace(false));
    let outcome = super::jsre::checked(|| analyze_uncached(e, opts));
    let expansion_limit = EXPANSION_LIMIT.with(|hit| hit.replace(previous || hit.get()));
    let Ok(outcome) = outcome else { return incomplete() };
    ANALYSED.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= ANALYSES_KEPT {
            cache.pop_back();
        }
        cache.push_front(Analysed { src: e.to_string(), opts: opts.clone(), reading, ctx, home, outcome: outcome.clone(), expansion_limit });
    });
    outcome
}

struct Analysed {
    src: String,
    opts: Opts,
    reading: u8,
    ctx: parser::Ctx,
    home: String,
    outcome: Outcome,
    expansion_limit: bool,
}

const ANALYSES_KEPT: usize = 16;
const ANALYSES_KEPT_MAX_BYTES: usize = 16 * 1024;

thread_local! {
    static ANALYSED: std::cell::RefCell<std::collections::VecDeque<Analysed>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

fn analyze_uncached(e: &str, opts: &Opts) -> Outcome {
    let parsed = parse_command(e);
    let r = gt(e, &parsed, opts, "first");
    let tree = match &parsed {
        Parsed::Tree(t) => Some(t.clone()),
        Parsed::Abort => None,
    };
    if let Outcome::Simple(s) = &r {
        if let Some(t) = &tree {
            if too_long_values(&s.commands) {
                return Outcome::Complex(too_complex_root_unreachable(t));
            }
        }
    }
    let misreading = tree.as_ref().and_then(|t| if parser::CTX.with(|c| c.borrow().no_misreading) { None } else { t.misreading });
    if let (Some(i), Outcome::Simple(_)) = (misreading, &r) {
        let mut tc = Tc::new(misreading_text(i));
        tc.differential = true;
        return Outcome::Complex(tc);
    }
    if let (Outcome::Simple(_), Some(t)) = (&r, &tree) {
        if !opts.reads_divergent_shapes && e.contains('(') && nested_reading_differs(t, e) {
            let mut tc = Tc::new("A nested command in this command can't be checked before it runs");
            tc.differential = true;
            tc.divergent_shape = true;
            tc.keeps_removal_verdict = true;
            return Outcome::Complex(tc);
        }
    }
    if let Outcome::Simple(s) = &r {
        if s.has_loop {
            let later = gt(e, &parsed, opts, "later");
            if later != r {
                let mut s2 = s.clone();
                s2.later_loop_passes_differ = true;
                return Outcome::Simple(s2);
            }
        }
    }
    r
}

pub fn analyze(e: &str) -> Outcome {
    analyze_with(e, &Opts::default())
}

fn too_long_values(cmds: &[Cmd]) -> bool {
    cmds.iter().any(|c| c.argv.iter().any(|a| a.encode_utf16().nth(10_000).is_some()) || c.env_vars.iter().any(|v| v.value.encode_utf16().nth(10_000).is_some()) || c.redirects.iter().any(|r| r.target.encode_utf16().nth(10_000).is_some()))
}

lre!(re_xr, r"[$<>]\((?!\(?\x03)", "");
lre!(re_zt, r"(?:^|[ \t\n;&|()<>])(?:#|(?:case|esac)(?=$|[ \t\n;&|()<>]))|(?:^|[^<])(?:<<(?![<\x02])|<<<+[<\x02])|\$(?=$|[ \t\n;&|)<>])", "");
lre!(re_heredoc_start_plain, r#"^(?:(?!(?:case|esac)$)\w+|'[^'\\\s()]+'|"[^"$`\\\s()]+")$"#, "");

struct Repl {
    start: usize,
    end: usize,
    left: String,
}

fn stand_in(e: &Node, t: &str) -> Option<String> {
    match e.ty.as_str() {
        "raw_string" => Some("''".into()),
        "string" => Some("\"\"".into()),
        "ansi_c_string" => Some("$''".into()),
        "simple_expansion" => Some("$x".into()),
        "comment" => Some(" #".into()),
        "heredoc_body" => if t == "line" { Some(" ".into()) } else { None },
        "heredoc_redirect" => if t == "substitution" && quoted_heredoc_shape(e) { Some("<<\x02".into()) } else { None },
        "command_substitution" => Some(if e.children.first().map(|c| c.ty.as_str()) == Some("$(") { "$(\x03)".to_string() } else { "``".to_string() }),
        "process_substitution" => Some(format!("{}(\x03)", e.text.chars().next().unwrap_or('<'))),
        "arithmetic_expansion" => if e.children.first().map(|c| c.ty.as_str()) == Some("$((") { Some("$((\x03))".into()) } else { None },
        _ => None,
    }
}

fn quoted_heredoc_shape(e: &Node) -> bool {
    let (Some(t), Some(n), Some(r), Some(i)) = (e.children.first(), e.children.get(1), e.children.get(2), e.children.get(3)) else { return false };
    if (t.ty != "<<" && t.ty != "<<-") || n.ty != "heredoc_start" || !re_heredoc_start_plain().is_match(&n.text) || r.ty != "heredoc_body" || r.start != n.end + 1 || i.ty != "heredoc_end" {
        return false;
    }
    let tail_ok = true;
    tail_ok && parser_heredoc_terminator_ok(&t.ty, &r.text, &i.text)
}

fn parser_heredoc_terminator_ok(op: &str, body: &str, delim: &str) -> bool {
    let t = format!("{body}{delim}");
    let joined = t.replace("\\\n", "");
    [t, joined].iter().all(|s| {
        let lines: Vec<&str> = s.split('\n').collect();
        let found = lines.iter().position(|l| {
            let f = if op == "<<-" { l.trim_start_matches('\t') } else { l };
            f == delim || f.starts_with(&format!("{delim})"))
        });
        found == Some(lines.len() - 1)
    })
}

fn replacements(e: &Node, t: &str) -> Vec<Repl> {
    let mut out = Vec::new();
    for n in &e.children {
        match stand_in(n, t) {
            None => out.extend(replacements(n, t)),
            Some(left) => out.push(Repl { start: n.start, end: n.end, left }),
        }
    }
    out
}

fn rewrite_text(e: &Node, bytes: &[u8], n: &str) -> String {
    let mut r = String::new();
    let mut i = e.start;
    let mut s = replacements(e, n);
    s.sort_by_key(|x| x.start);
    let latin = |a: usize, b: usize| -> String { bytes.get(a..b.min(bytes.len())).unwrap_or(&[]).iter().map(|&c| c as char).collect() };
    for o in s {
        if o.start >= i {
            r.push_str(&latin(i, o.start));
            r.push_str(&o.left);
            i = o.end;
        }
    }
    r.push_str(&latin(i, e.end));
    let c: Vec<char> = r.chars().collect();
    let mut out = String::new();
    let mut k = 0;
    while k < c.len() {
        if c[k] == '\\' && k + 1 < c.len() {
            let a = c[k + 1];
            if a == '\n' {
            } else if a == ' ' || a == '\t' {
                out.push(a);
            } else {
                out.push('_');
            }
            k += 2;
        } else {
            out.push(c[k]);
            k += 1;
        }
    }
    out
}

fn single_group(e: &str) -> bool {
    let mut t = 0i64;
    let c: Vec<char> = e.chars().collect();
    for n in 0..c.len() {
        if c[n] == '(' {
            t += 1;
        } else if c[n] == ')' {
            t -= 1;
            if t == 0 {
                return n == c.len() - 1;
            }
        }
    }
    false
}

fn nested_differs(e: &Node, bytes: &[u8], n: bool) -> bool {
    let r = e.children.first().map(|c| c.ty.as_str());
    if e.ty == "process_substitution" || (e.ty == "command_substitution" && r == Some("$(")) {
        let s = rewrite_text(e, bytes, "substitution");
        let sc: Vec<char> = s.chars().collect();
        let inner: String = if sc.len() >= 3 { sc[2..sc.len() - 1].iter().collect() } else { String::new() };
        let rest: String = sc.iter().skip(1).collect();
        if n || re_zt().is_match(&inner) || !single_group(&rest) {
            return true;
        }
    } else if r == Some("$((") {
        let s = rewrite_text(e, bytes, "substitution");
        let rest: String = s.chars().skip(1).collect();
        if !single_group(&rest) {
            return true;
        }
    }
    let i = n
        || e.ty == "arithmetic_expansion"
        || e.ty == "c_style_for_statement"
        || r == Some("((")
        || (e.ty == "string" && e.children.iter().enumerate().any(|(s, o)| o.ty == "$" && e.children.get(s + 1).is_some_and(|nx| nx.text.starts_with('['))));
    e.children.iter().any(|s| nested_differs(s, bytes, i))
}

fn nested_reading_differs(t: &N, src: &str) -> bool {
    let bytes = src.as_bytes();
    let n = rewrite_text(t, bytes, "line");
    let found = re_xr().find_from(&n, 0);
    if let Some((s, _)) = found {
        let tail = &n[s..];
        let skip: usize = tail.chars().take(2).map(|c| c.len_utf8()).sum();
        if re_zt().is_match(&tail[skip..]) {
            return true;
        }
    }
    nested_differs(t, bytes, false)
}
