use super::classify::{is_null_target, Behavior, Ctx, Decision, Why};
use super::parse::{Element, Parsed, Statement};
use super::readonly::{self as ro, tt, voe, wqe};
use super::{be, is_dash, jp, n_we, o_re, q4};
use crate::bash_ast::jsre::re;
use crate::bash_ast::perm::{self, PC, PR};

pub(crate) struct Spec {
    pub op: &'static str,
    pub path_params: &'static [&'static str],
    pub leaf_only: &'static [&'static str],
    pub switches: &'static [&'static str],
    pub value_params: &'static [&'static str],
    pub positional_skip: usize,
    pub optional_write: bool,
}

const P: &[&str] = &["-path", "-literalpath", "-pspath", "-lp"];

const fn s(op: &'static str, path_params: &'static [&'static str], switches: &'static [&'static str], value_params: &'static [&'static str]) -> Spec {
    Spec { op, path_params, leaf_only: &[], switches, value_params, positional_skip: 0, optional_write: false }
}

static TABLE: &[(&str, Spec)] = &[
    ("set-content", s("write", P, &["-passthru", "-force", "-whatif", "-confirm", "-usetransaction", "-nonewline", "-asbytestream"], &["-value", "-filter", "-include", "-exclude", "-credential", "-encoding", "-stream"])),
    ("add-content", s("write", P, &["-passthru", "-force", "-whatif", "-confirm", "-usetransaction", "-nonewline", "-asbytestream"], &["-value", "-filter", "-include", "-exclude", "-credential", "-encoding", "-stream"])),
    ("remove-item", s("write", P, &["-recurse", "-force", "-whatif", "-confirm", "-usetransaction"], &["-filter", "-include", "-exclude", "-credential", "-stream"])),
    ("clear-content", s("write", P, &["-force", "-whatif", "-confirm", "-usetransaction"], &["-filter", "-include", "-exclude", "-credential", "-stream"])),
    ("out-file", s("write", &["-filepath", "-path", "-literalpath", "-pspath", "-lp"], &["-append", "-force", "-noclobber", "-nonewline", "-whatif", "-confirm"], &["-inputobject", "-encoding", "-width"])),
    ("tee-object", s("write", &["-filepath", "-path", "-literalpath", "-pspath", "-lp"], &["-append"], &["-inputobject", "-variable", "-encoding"])),
    ("export-csv", s("write", P, &["-append", "-force", "-noclobber", "-notypeinformation", "-includetypeinformation", "-useculture", "-noheader", "-whatif", "-confirm"], &["-inputobject", "-delimiter", "-encoding", "-quotefields", "-usequotes"])),
    ("export-clixml", s("write", P, &["-force", "-noclobber", "-whatif", "-confirm"], &["-inputobject", "-depth", "-encoding"])),
    ("new-item", Spec { op: "write", path_params: &["-path", "-literalpath", "-pspath", "-lp", "-target"], leaf_only: &["-name"], switches: &["-force", "-whatif", "-confirm", "-usetransaction"], value_params: &["-itemtype", "-value", "-credential", "-type"], positional_skip: 0, optional_write: false }),
    ("copy-item", s("write", &["-path", "-literalpath", "-pspath", "-lp", "-destination"], &["-container", "-force", "-passthru", "-recurse", "-whatif", "-confirm", "-usetransaction"], &["-filter", "-include", "-exclude", "-credential", "-fromsession", "-tosession"])),
    ("move-item", s("write", &["-path", "-literalpath", "-pspath", "-lp", "-destination"], &["-force", "-passthru", "-whatif", "-confirm", "-usetransaction"], &["-filter", "-include", "-exclude", "-credential"])),
    ("rename-item", s("write", P, &["-force", "-passthru", "-whatif", "-confirm", "-usetransaction"], &["-newname", "-credential", "-filter", "-include", "-exclude"])),
    ("set-item", s("write", P, &["-force", "-passthru", "-whatif", "-confirm", "-usetransaction"], &["-value", "-credential", "-filter", "-include", "-exclude"])),
    ("get-content", s("read", P, &["-force", "-usetransaction", "-wait", "-raw", "-asbytestream"], &["-readcount", "-totalcount", "-tail", "-first", "-head", "-last", "-filter", "-include", "-exclude", "-credential", "-delimiter", "-encoding", "-stream"])),
    ("get-childitem", s("read", P, &["-recurse", "-force", "-name", "-usetransaction", "-followsymlink", "-directory", "-file", "-hidden", "-readonly", "-system"], &["-filter", "-include", "-exclude", "-depth", "-attributes", "-credential"])),
    ("get-item", s("read", P, &["-force", "-usetransaction"], &["-filter", "-include", "-exclude", "-credential", "-stream"])),
    ("get-itemproperty", s("read", P, &["-usetransaction"], &["-name", "-filter", "-include", "-exclude", "-credential"])),
    ("get-itempropertyvalue", s("read", P, &["-usetransaction"], &["-name", "-filter", "-include", "-exclude", "-credential"])),
    ("get-filehash", s("read", P, &[], &["-algorithm", "-inputstream"])),
    ("get-acl", s("read", P, &["-audit", "-allcentralaccesspolicies", "-usetransaction"], &["-inputobject", "-filter", "-include", "-exclude"])),
    ("get-module", s("read", &["-name", "-fullyqualifiedname"], &["-listavailable", "-all", "-refresh", "-skipeditioncheck"], &["-psedition", "-pssession", "-cimsession"])),
    ("format-hex", s("read", P, &["-raw"], &["-inputobject", "-encoding", "-count", "-offset"])),
    ("test-path", s("read", P, &["-isvalid", "-usetransaction"], &["-filter", "-include", "-exclude", "-pathtype", "-credential", "-olderthan", "-newerthan"])),
    ("resolve-path", s("read", P, &["-relative", "-usetransaction", "-force"], &["-credential", "-relativebasepath"])),
    ("convert-path", s("read", P, &["-usetransaction"], &[])),
    ("select-string", s("read", P, &["-simplematch", "-casesensitive", "-quiet", "-list", "-notmatch", "-allmatches", "-noemphasis", "-raw"], &["-inputobject", "-pattern", "-include", "-exclude", "-encoding", "-context", "-culture"])),
    ("set-location", s("read", P, &["-passthru", "-usetransaction"], &["-stackname"])),
    ("push-location", s("read", P, &["-passthru", "-usetransaction"], &["-stackname"])),
    ("pop-location", s("read", &[], &["-passthru", "-usetransaction"], &["-stackname"])),
    ("select-xml", s("read", P, &[], &["-xml", "-content", "-xpath", "-namespace"])),
    ("get-winevent", s("read", &["-path"], &["-force", "-oldest"], &["-listlog", "-logname", "-listprovider", "-providername", "-maxevents", "-computername", "-credential", "-filterxpath", "-filterxml", "-filterhashtable"])),
    ("invoke-webrequest", Spec { op: "write", path_params: &["-outfile", "-infile"], leaf_only: &[], switches: &["-allowinsecureredirect", "-allowunencryptedauthentication", "-disablekeepalive", "-nobodyprogress", "-passthru", "-preservefileauthorizationmetadata", "-resume", "-skipcertificatecheck", "-skipheadervalidation", "-skiphttperrorcheck", "-usebasicparsing", "-usedefaultcredentials"], value_params: &["-uri", "-method", "-body", "-contenttype", "-headers", "-maximumredirection", "-maximumretrycount", "-proxy", "-proxycredential", "-retryintervalsec", "-sessionvariable", "-timeoutsec", "-token", "-transferencoding", "-useragent", "-websession", "-credential", "-authentication", "-certificate", "-certificatethumbprint", "-form", "-httpversion"], positional_skip: 1, optional_write: true }),
    ("invoke-restmethod", Spec { op: "write", path_params: &["-outfile", "-infile"], leaf_only: &[], switches: &["-allowinsecureredirect", "-allowunencryptedauthentication", "-disablekeepalive", "-followrellink", "-nobodyprogress", "-passthru", "-preservefileauthorizationmetadata", "-resume", "-skipcertificatecheck", "-skipheadervalidation", "-skiphttperrorcheck", "-usebasicparsing", "-usedefaultcredentials"], value_params: &["-uri", "-method", "-body", "-contenttype", "-headers", "-maximumfollowrellink", "-maximumredirection", "-maximumretrycount", "-proxy", "-proxycredential", "-responseheaderstvariable", "-retryintervalsec", "-sessionvariable", "-statuscodevariable", "-timeoutsec", "-token", "-transferencoding", "-useragent", "-websession", "-credential", "-authentication", "-certificate", "-certificatethumbprint", "-form", "-httpversion"], positional_skip: 1, optional_write: true }),
    ("expand-archive", s("write", &["-path", "-literalpath", "-pspath", "-lp", "-destinationpath"], &["-force", "-passthru", "-whatif", "-confirm"], &[])),
    ("compress-archive", s("write", &["-path", "-literalpath", "-pspath", "-lp", "-destinationpath"], &["-force", "-update", "-passthru", "-whatif", "-confirm"], &["-compressionlevel"])),
    ("set-itemproperty", s("write", P, &["-passthru", "-force", "-whatif", "-confirm", "-usetransaction"], &["-name", "-value", "-type", "-filter", "-include", "-exclude", "-credential", "-inputobject"])),
    ("new-itemproperty", s("write", P, &["-force", "-whatif", "-confirm", "-usetransaction"], &["-name", "-value", "-propertytype", "-type", "-filter", "-include", "-exclude", "-credential"])),
    ("remove-itemproperty", s("write", P, &["-force", "-whatif", "-confirm", "-usetransaction"], &["-name", "-filter", "-include", "-exclude", "-credential"])),
    ("clear-item", s("write", P, &["-force", "-whatif", "-confirm", "-usetransaction"], &["-filter", "-include", "-exclude", "-credential"])),
    ("export-alias", s("write", P, &["-append", "-force", "-noclobber", "-passthru", "-whatif", "-confirm"], &["-name", "-description", "-scope", "-as"])),
];

pub(crate) fn spec(name: &str) -> Option<&'static Spec> {
    TABLE.iter().find(|(key, _)| *key == name).map(|(_, s)| s)
}

pub(crate) fn writes_paths(name: &str) -> bool {
    spec(name).is_some()
}

fn binds(e: &str, spec: &Spec) -> &'static str {
    let rda = ro::common_value_params();
    let switches: Vec<&str> = spec.switches.iter().chain(ro::COMMON_SWITCHES).copied().collect();
    let values: Vec<&str> = spec.value_params.iter().copied().chain(rda).collect();
    let groups: [(&'static str, &[&str]); 4] = [("path", spec.path_params), ("leafOnly", spec.leaf_only), ("switch", &switches), ("value", &values)];
    let (mut exact, mut prefixed, mut mixed): (Vec<&'static str>, Vec<(&str, &'static str)>, bool) = (Vec::new(), Vec::new(), false);
    for (kind, list) in groups {
        for r in list.iter() {
            if *r == e {
                if !exact.contains(&kind) {
                    exact.push(kind);
                }
            } else if e.chars().count() > 1 && r.starts_with(e) {
                if let Some((_, prior)) = prefixed.iter().find(|(name, _)| *name == *r) {
                    if *prior != kind {
                        mixed = true;
                    }
                }
                prefixed.retain(|(name, _)| *name != *r);
                prefixed.push((r, kind));
            }
        }
    }
    if exact.len() > 1 {
        return "ambiguous";
    }
    if let Some(h) = exact.first() {
        return if *h == "value" && (mixed || prefixed.iter().any(|(_, g)| *g != "value")) { "ambiguous" } else { h };
    }
    if mixed || prefixed.len() > 1 {
        return "ambiguous";
    }
    prefixed.first().map(|(_, b)| *b).unwrap_or("unknown")
}

fn je(e: &str) -> String {
    if !cfg!(windows) {
        return e.to_string();
    }
    let mut out = String::new();
    let mut seg = String::new();
    for c in e.chars() {
        if c == '/' || c == '\\' {
            out.push_str(&voe(&seg));
            seg.clear();
            out.push(c);
        } else {
            seg.push(c);
        }
    }
    out.push_str(&voe(&seg));
    out
}

fn ft_unreadable(e: &str) -> bool {
    if e.chars().any(super::is_quote) || e.contains('\u{180e}') {
        return true;
    }
    let s = be(e);
    s.contains(',') || s.starts_with('(') || s.starts_with('[') || s.contains('`') || s.contains("@(") || s.starts_with('@') || s.contains('$')
}

fn dirs_list(e: &[String]) -> String {
    if e.len() <= 5 {
        return e.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ");
    }
    format!("{}, and {} more", e[..5].iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", "), e.len() - 5)
}

fn tilde(e: &str, home: &str) -> String {
    if e == "~" || e.starts_with("~/") || e.starts_with("~\\") { format!("{home}{}", &e[1..]) } else { e.to_string() }
}

pub(crate) struct Bound {
    pub paths: Vec<String>,
    pub op: &'static str,
    pub unvalidatable: bool,
    pub optional_write: bool,
}

pub(crate) fn bound(e: &Element) -> Bound {
    let s = tt(&e.name);
    let Some(o) = spec(&s) else { return Bound { paths: vec![], op: "read", unvalidatable: false, optional_write: false } };
    let (h, b) = (&e.args, e.element_types.as_deref());
    let mut m: Vec<String> = Vec::new();
    let mut y = false;
    let mut g = 0usize;
    let mut positional: Vec<String> = Vec::new();
    let check = |i: usize, y: &mut bool| {
        if let Some(b) = b {
            if let Some(k) = b.get(i + 1) {
                if *k != "StringConstant" && *k != "Parameter" {
                    *y = true;
                }
            }
        }
    };
    let mut i = 0;
    while i < h.len() {
        let arg = &h[i];
        if arg.is_empty() {
            positional.push(String::new());
            i += 1;
            continue;
        }
        let kind = b.and_then(|b| b.get(i + 1)).copied();
        if wqe(arg, kind) {
            let first = arg.chars().next().unwrap();
            let ee = format!("-{}", &arg[first.len_utf8()..]);
            let q = ee.get(1..).and_then(|r| r.find(':')).map(|q| q + 1);
            let name = match q { Some(q) => ee[..q].to_lowercase(), None => ee.to_lowercase() };
            let j = binds(&name, o);
            let value_of = |q: usize| arg[arg.len() - (ee.len() - q - 1)..].to_string();
            match j {
                "path" | "leafOnly" => {
                    let mut z: Option<String> = None;
                    if let Some(q) = q {
                        let se = value_of(q);
                        if ft_unreadable(&se) {
                            y = true;
                        }
                        z = Some(be(&se).to_string());
                    } else if let Some(se) = h.get(i + 1) {
                        if !se.is_empty() && !wqe(se, b.and_then(|b| b.get(i + 2)).copied()) {
                            z = Some(se.clone());
                            check(i + 1, &mut y);
                            i += 1;
                        }
                    }
                    if j == "path" {
                        if let Some(z) = z.filter(|z| !z.is_empty()) {
                            m.push(z);
                        }
                    } else if let Some(z) = z {
                        if z.contains(['/', '\\']) || z == "." || z == ".." {
                            y = true;
                        } else {
                            m.push(z);
                        }
                    }
                }
                "switch" => {}
                "value" => {
                    if let Some(q) = q {
                        if ft_unreadable(&value_of(q)) {
                            y = true;
                        }
                    } else if let Some(z) = h.get(i + 1) {
                        if !z.is_empty() && !wqe(z, b.and_then(|b| b.get(i + 2)).copied()) {
                            check(i + 1, &mut y);
                            i += 1;
                        }
                    }
                }
                _ => {
                    y = true;
                    if let Some(z) = h.get(i + 1) {
                        if !z.is_empty() && !wqe(z, b.and_then(|b| b.get(i + 2)).copied()) {
                            m.push(z.clone());
                        }
                    }
                    if let Some(q) = q {
                        m.push(be(&value_of(q)).to_string());
                    }
                }
            }
            i += 1;
            continue;
        }
        if g < o.positional_skip {
            g += 1;
            i += 1;
            continue;
        }
        g += 1;
        check(i, &mut y);
        m.push(arg.clone());
        positional.push(arg.clone());
        i += 1;
    }
    Bound { paths: m, op: o.op, unvalidatable: y, optional_write: o.optional_write }
}

fn has_dotdot(e: &str) -> bool {
    re(r"(?:^|[\\/])\.\.(?:[\\/]|$)", "").is_match(e)
}

fn glob_dir(e: &str) -> String {
    let Some(s) = perm::glob_index(e) else { return e.to_string() };
    let o = &e[..s];
    match o.rfind(['/', '\\']) {
        None => ".".into(),
        Some(c) => {
            let d = &o[..c + 1];
            if d.is_empty() { "/".into() } else { d.to_string() }
        }
    }
}

fn absolute(cwd: &str, p: &str) -> String {
    perm::absolute(cwd, p)
}

fn rule_kind(op: &str) -> &'static str {
    if op == "read" { "read" } else { "edit" }
}

fn deny_rule(e: &str, cwd: &str, ctx: &Ctx, op: &str) -> Option<(String, &'static str)> {
    if e.is_empty() || e.contains('\0') {
        return None;
    }
    let m = tilde(&je(e), &ctx.env.home);
    let h = absolute(cwd, &m);
    let (b, _) = perm::realpath(&h);
    for spelling in [b.clone(), h] {
        if let Some(code) = (ctx.env.denied)(&spelling, rule_kind(op)) {
            return Some((b, code));
        }
    }
    None
}

pub(crate) struct Checked {
    pub allowed: bool,
    pub resolved: String,
    pub why: Option<Why>,
}

fn refused(resolved: impl Into<String>, reason: impl Into<String>) -> Checked {
    Checked { allowed: false, resolved: resolved.into(), why: Some(Why::Other { reason: reason.into(), stands_for_deny_rules: false, miss: None }) }
}

fn ruled(resolved: String, code: &'static str) -> Checked {
    Checked { allowed: false, resolved, why: Some(Why::Rule(super::classify::RuleRef { content: String::new(), behavior: "deny", source: code })) }
}

fn from_pc(pc: PC) -> (bool, String, Option<Why>) {
    let why = pc.reason.map(|r| match r {
        PR::Other(reason) => Why::Other { reason, stands_for_deny_rules: false, miss: None },
        PR::Safety { reason, approvable, breaker, also } => Why::Safety { reason, approvable, breaker: breaker.and_then(|b| static_breaker(&b)), also: also.iter().filter_map(|a| static_breaker(a)).collect() },
        PR::Rule { code } => Why::Rule(super::classify::RuleRef { content: String::new(), behavior: "deny", source: code }),
    });
    (pc.allowed, pc.resolved, why)
}

fn static_breaker(e: &str) -> Option<&'static str> {
    const KNOWN: &[&str] = &["outsideReadsBlocked", "unfinishedCheck", "suspiciousWindowsPath", "claudeSettingsFile", "internalHardDeny", "dangerousRemoval", "removalCheckedWhenRun"];
    KNOWN.iter().find(|k| **k == e).copied()
}

pub(crate) fn we(e: &str, cwd: &str, ctx: &Ctx, op: &str, skip_glob: bool) -> Checked {
    let h = q4(e);
    let quoted = h != e;
    if quoted {
        let mut spellings: Vec<String> = Vec::new();
        for w in [e.replace('\\', "/"), o_re(e).replace('\\', "/"), n_we(e).replace('\\', "/")] {
            let push = |x: String, s: &mut Vec<String>| if !s.contains(&x) { s.push(x) };
            push(w.clone(), &mut spellings);
            if w.contains('`') {
                push(jp(&w), &mut spellings);
            }
            if let Some(at) = w.find("::") {
                let v = w[at + 2..].to_string();
                if v.contains('`') {
                    push(jp(&v), &mut spellings);
                }
                push(v, &mut spellings);
            }
        }
        for w in &spellings {
            if let Some((resolved, code)) = deny_rule(w, cwd, ctx, op) {
                return ruled(resolved, code);
            }
        }
    }
    let quote_refusal = |resolved: String| refused(resolved, "Paths containing quote characters cannot be statically validated and require manual approval");
    let r = tilde(&h, &ctx.env.home).replace('\\', "/");
    if re(r"^~[^/]", "").is_match(&r) {
        return refused(r, "Paths beginning with ~user cannot be statically validated and require manual approval");
    }
    if r.contains('`') {
        if let Some((resolved, code)) = deny_rule(&jp(&r), cwd, ctx, op) {
            return ruled(resolved, code);
        }
        return refused(r, "Backtick escape characters in paths cannot be statically validated and require manual approval");
    }
    if let Some(at) = r.find("::") {
        if let Some((resolved, code)) = deny_rule(&r[at + 2..], cwd, ctx, op) {
            return ruled(resolved, code);
        }
        return refused(r, "Module-qualified provider paths (::) cannot be statically validated and require manual approval");
    }
    if cfg!(windows) && re(r"^[a-z]:(?![/\\])", "i").is_match(&r) {
        return refused(r.clone(), format!("Path '{}' is drive-relative (resolves against the per-drive current directory, which cannot be statically validated) and requires manual approval", if quoted { e } else { &r }));
    }
    let r = je(&r);
    if super::classify::unc(&r) || re(r"DavWWWRoot", "i").is_match(&r) || re(r"@SSL@", "i").is_match(&r) {
        return refused(r, "UNC paths are blocked because they can trigger network requests and credential leakage");
    }
    if r.contains(['$', '%']) {
        return refused(r, "Variable expansion syntax in paths requires manual approval");
    }
    if re(if cfg!(windows) { r"^[a-z0-9]{2,}:" } else { r"^[a-z0-9]+:" }, "i").is_match(&r) {
        return refused(r.clone(), format!("Path '{}' uses a non-filesystem provider and requires manual approval", if quoted { e } else { &r }));
    }
    if perm::dotdot_after_segment(&r) {
        if let Some((resolved, code)) = deny_rule(&r, cwd, ctx, op) {
            return ruled(resolved, code);
        }
        return refused(absolute(cwd, &r), "Path contains '..' traversal after a directory segment, which may follow a symlink outside the working directory");
    }
    if !skip_glob && perm::glob_index(&r).is_some() {
        if op == "write" || op == "create" {
            return refused(r, "Glob patterns are not allowed in write operations. Please specify an exact file path.");
        }
        let glob_reason = "Glob patterns in paths cannot be statically validated \u{2014} symlinks inside the glob expansion are not examined. Requires manual approval.";
        if has_dotdot(&r) {
            let (ee, _) = perm::realpath(&absolute(cwd, &r));
            if let Some(code) = (ctx.env.denied)(&ee, rule_kind(op)) {
                return ruled(ee, code);
            }
            if quoted {
                return quote_refusal(ee);
            }
            return refused(ee, glob_reason);
        }
        let (v, _) = perm::realpath(&absolute(cwd, &glob_dir(&r)));
        if let Some(code) = (ctx.env.denied)(&v, rule_kind(op)) {
            return ruled(v, code);
        }
        return refused(v, glob_reason);
    }
    let s_ = absolute(cwd, &r);
    let (allowed, resolved, why) = from_pc(perm::chi(&ctx.env.with_cwd(cwd), &s_, op));
    if quoted && allowed {
        return quote_refusal(resolved);
    }
    if quoted && !allowed && matches!(why, Some(Why::Safety { .. })) {
        return Checked { allowed: false, resolved, why: Some(Why::Safety { reason: format!("Path '{e}' resolves near a sensitive file under quote-stripping and cannot be statically validated; requires manual approval"), approvable: false, breaker: None, also: vec![] }) };
    }
    Checked { allowed, resolved, why }
}

fn unquoted(e: &str) -> bool {
    q4(e) == e
}

fn protected(e: &str, ctx: &Ctx) -> bool {
    super::protected(e, &ctx.env.home)
}

fn critical(e: &str, ctx: &Ctx) -> bool {
    crate::bash_ast::rm::critical_path(e, &ctx.env.home)
}

fn critical_resolved(e: &str, cwd: &str, ctx: &Ctx) -> Option<String> {
    let mut o: Vec<String> = Vec::new();
    for c in [e.to_string(), o_re(e), n_we(e)] {
        if !o.contains(&c) {
            o.push(c);
        }
    }
    for c in o.clone() {
        if c.contains('`') && !o.contains(&jp(&c)) {
            o.push(jp(&c));
        }
        if let Some(at) = c.find("::") {
            let m = c[at + 2..].to_string();
            if m.contains('`') && !o.contains(&jp(&m)) {
                o.push(jp(&m));
            }
            if !o.contains(&m) {
                o.push(m);
            }
        }
    }
    for c in o {
        let m = je(&tilde(&c, &ctx.env.home).replace('\\', "/"));
        if m.is_empty() {
            continue;
        }
        let (b, _) = perm::realpath(&absolute(cwd, &m));
        if critical(&b, ctx) {
            return Some(b);
        }
    }
    None
}

fn removal(path: &str, message: Option<String>) -> Decision {
    let mut d = Decision::other(Behavior::Deny, super::REMOVAL_REASON);
    d.message = message.unwrap_or_else(|| super::Refusal::removal_message(path));
    d.why = Some(Why::Safety { reason: super::REMOVAL_REASON.into(), approvable: false, breaker: None, also: vec![] });
    d
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum K {
    Literal,
    Expands,
    Unknown,
}

fn kind_of(e: Option<&str>) -> K {
    match e {
        None | Some("StringConstant") => K::Literal,
        Some("ExpandableString") => K::Expands,
        _ => K::Unknown,
    }
}

fn join_kind(e: K, s: K) -> K {
    if e == K::Unknown || s == K::Unknown {
        K::Unknown
    } else if e == K::Expands || s == K::Expands {
        K::Expands
    } else {
        K::Literal
    }
}

fn is_cmd(e: &str) -> bool {
    let s = e.trim_end_matches(['.', ' ']);
    let last = s.rsplit(['\\', '/']).next().unwrap_or(s);
    re(r"^cmd(?:\.exe)?$", "i").is_match(last)
}

#[derive(Clone, Debug)]
struct Ch {
    ch: char,
    kind: K,
}

#[derive(Clone, Debug)]
struct Tok {
    text: String,
    kind: K,
    sep: bool,
}

fn unquoted_space(e: &str) -> bool {
    let chars: Vec<char> = e.chars().collect();
    let mut s = false;
    for (o, c) in chars.iter().enumerate() {
        if *c == '"' && (o == 0 || chars[o - 1] != '\\') {
            s = !s;
        } else if !s && ((c.is_whitespace() && *c != '\u{feff}') || *c == '\u{85}') {
            return true;
        }
    }
    false
}

fn stop_parsing_at(e: &str) -> Option<usize> {
    let chars: Vec<(usize, char)> = e.char_indices().collect();
    let mut s: Option<char> = None;
    let mut o = 0;
    while o < chars.len() {
        let (at, c) = chars[o];
        if c == '`' && s != Some('\'') {
            o += 2;
            continue;
        }
        if let Some(q) = s {
            if c == q {
                s = None;
            }
        } else if c == '"' || c == '\'' {
            s = Some(c);
        } else if e[at..].starts_with("--%") && (o == 0 || chars[o - 1].1.is_whitespace()) && (at + 3 == e.len() || e[at + 3..].chars().next().is_some_and(char::is_whitespace)) {
            return Some(at);
        }
        o += 1;
    }
    None
}

fn cmd_line(e: &Element) -> Option<Vec<Ch>> {
    let types = e.element_types.as_deref();
    if kind_of(types.and_then(|t| t.first()).copied()) != K::Literal || !is_cmd(&e.name) {
        return None;
    }
    let s = stop_parsing_at(&e.text);
    let o = s.map(|s| e.text[s + 3..].trim_start().to_string());
    let c = |x: &str| s.is_some() && re(r"^--%(?:$|\s)", "").is_match(x);
    let m = e.args.iter().any(|x| c(x));
    let mut h: Vec<(String, K, bool)> = Vec::new();
    let mut b = false;
    for (i, arg) in e.args.iter().enumerate() {
        let mut text = arg.clone();
        let mut kind = kind_of(types.and_then(|t| t.get(i + 1)).copied());
        if !b && o.is_some() && !m && i == e.args.len() - 1 {
            b = true;
            text = o.clone().unwrap();
        }
        if !b && c(&text) {
            b = true;
            text = text[3..].trim_start().to_string();
            if text.is_empty() {
                continue;
            }
        }
        if b {
            kind = K::Literal;
        }
        if !text.is_empty() || b {
            h.push((text, kind, b));
        }
    }
    let y = h.iter().position(|(t, k, _)| *k != K::Unknown && re(r"^/[ckr](?:$|\s)", "i").is_match(t))?;
    let mut g: Vec<Ch> = Vec::new();
    for (si, (text, kind, verbatim)) in h.iter().enumerate().skip(y) {
        let o = if si == y { text.chars().skip(2).collect::<String>().trim_start().to_string() } else { text.clone() };
        if si == y && o.is_empty() {
            continue;
        }
        if !g.is_empty() {
            g.push(Ch { ch: ' ', kind: K::Literal });
        }
        let quote = !verbatim && si > y && unquoted_space(&o);
        let body = if quote { format!("\"{o}\"") } else { o };
        g.extend(body.chars().map(|ch| Ch { ch, kind: *kind }));
    }
    if let Some(r) = g.iter().position(|c| !c.ch.is_whitespace()) {
        if g[r].ch == '"' {
            let last = (r + 1..g.len()).rev().find(|i| g[*i].ch == '"');
            g = g.into_iter().enumerate().filter(|(i, _)| *i != r && Some(*i) != last).map(|(_, c)| c).collect();
        }
    }
    Some(g)
}

fn cmd_tokens(e: &[Ch]) -> Vec<Tok> {
    let mut s: Vec<Tok> = Vec::new();
    let (mut o, mut c, mut m, mut h) = (String::new(), K::Literal, false, 0i32);
    let flush = |s: &mut Vec<Tok>, o: &mut String, c: &mut K| {
        if !o.is_empty() {
            s.push(Tok { text: std::mem::take(o), kind: *c, sep: false });
        }
        *c = K::Literal;
    };
    let mut y = 0;
    while y < e.len() {
        let (g, r) = (e[y].ch, e[y].kind);
        if m {
            o.push(g);
            c = join_kind(c, r);
            m = g != '"';
            y += 1;
            continue;
        }
        if g == '^' && y + 1 < e.len() {
            y += 1;
            o.push(e[y].ch);
            c = join_kind(c, join_kind(r, e[y].kind));
            y += 1;
            continue;
        }
        if "&|<>".contains(g) || (g == '(' && o.is_empty()) || (g == ')' && h > 0) {
            flush(&mut s, &mut o, &mut c);
            h += if g == '(' { 1 } else if g == ')' { -1 } else { 0 };
            s.push(Tok { text: g.to_string(), kind: r, sep: true });
            y += 1;
            continue;
        }
        if matches!(g, ' ' | '\t' | '\r' | '\n' | '\u{b}' | '\u{c}' | ',' | ';' | '=') {
            flush(&mut s, &mut o, &mut c);
            y += 1;
            continue;
        }
        if g == '"' {
            m = true;
        }
        o.push(g);
        c = join_kind(c, r);
        y += 1;
    }
    flush(&mut s, &mut o, &mut c);
    s
}

#[derive(Clone)]
struct CdState {
    seen: bool,
    target: Option<String>,
}

struct Operand {
    verb: String,
    text: String,
    emptied: Option<(String, String)>,
    after_cd: bool,
    cd_target: Option<String>,
}

struct Escapes<'a> {
    text: &'a str,
    operands: Vec<Operand>,
}

impl Escapes<'_> {
    fn counts(&self, y: &str) -> (usize, usize) {
        let var = re(r"^\$[\p{L}\p{Nd}_:]+$", "").is_match(y);
        let (mut copies, mut escaped) = (0, 0);
        let mut from = 0;
        while let Some(at) = self.text[from..].find(y).map(|a| a + from) {
            from = at + y.len().max(1);
            if var && self.text[at + y.len()..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == ':') {
                continue;
            }
            let ticks = self.text[..at].chars().rev().take_while(|c| *c == '`').count();
            copies += 1;
            escaped += ticks % 2;
            if from > self.text.len() {
                break;
            }
        }
        (copies, escaped)
    }
    fn every_copy_escaped(&self, y: &str) -> bool {
        let (c, e) = self.counts(y);
        c > 0 && e == c
    }
    fn some_copy_escaped(&self, y: &str) -> bool {
        self.counts(y).1 > 0
    }
}

fn var_end(e: &str, s: usize) -> usize {
    let rest = &e[s + 1..];
    match rest.chars().next() {
        Some('{') => rest[1..].find('}').map(|m| s + 1 + 1 + m + 1).unwrap_or(e.len()),
        Some('(') => {
            let mut depth = 0;
            for (h, c) in e[s + 1..].char_indices() {
                if c == '(' {
                    depth += 1;
                } else if c == ')' {
                    depth -= 1;
                    if depth == 0 {
                        return s + 1 + h + 1;
                    }
                }
            }
            e.len()
        }
        Some('$' | '^' | '?') => s + 2,
        _ => {
            let n = rest.char_indices().find(|(_, c)| !(c.is_alphanumeric() || *c == '_' || *c == ':')).map(|(i, _)| i).unwrap_or(rest.len());
            if n == 0 { s } else { s + 1 + n }
        }
    }
}

fn emptied(e: &str, keep: &dyn Fn(&str) -> bool) -> (String, Option<String>) {
    let (mut o, mut c, mut m) = (String::new(), None, 0);
    while m < e.len() {
        let h = if e[m..].starts_with('$') { var_end(e, m) } else { m };
        let step = e[m..].chars().next().map_or(1, char::len_utf8);
        if h == m || keep(&e[m..h]) {
            let end = h.max(m + step);
            o.push_str(&e[m..end]);
            m = end;
            continue;
        }
        c.get_or_insert_with(|| o.clone());
        m = h;
    }
    (o, c)
}

fn cmd_vars(e: &str) -> String {
    if !e.contains('%') {
        return e.to_string();
    }
    let env: Vec<(String, String)> = crate::runtime_env::vars().map(|(k, v)| (k.to_lowercase(), v)).collect();
    re(r"%([^%:]+)%", "").replace_with(e, |c| {
        let name = c[1].to_lowercase();
        env.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone()).unwrap_or_else(|| c[0].to_string())
    })
}

fn past_redirect(e: &[Tok], s: usize) -> usize {
    let mut o = s;
    while e.get(o + 1).is_some_and(|t| t.sep && ["<", ">", "&"].contains(&t.text.as_str())) {
        o += 1;
    }
    if e.get(o + 1).is_some_and(|t| !t.sep) { o + 1 } else { o }
}

fn command_end(e: &[Tok], s: usize, o: usize) -> usize {
    let mut c = s;
    while c < o {
        let m = &e[c];
        if !m.sep {
            c += 1;
        } else if m.text == "<" || m.text == ">" {
            c = past_redirect(e, c) + 1;
        } else {
            break;
        }
    }
    c
}

fn cd_target(e: &Tok, s: &[Tok], o: usize) -> Option<String> {
    let c = re(r"^(cd|chdir|pushd)(?![a-z])", "i").captures(&e.text)?;
    let word = c.get(1)?.as_str().to_lowercase();
    let len = c.get(0)?.end();
    let mut m = o;
    while m < s.len() && !s[m].sep {
        m += 1;
    }
    let mut h: Vec<Tok> = std::iter::once(Tok { text: e.text[len..].to_string(), ..e.clone() }).chain(s[o..m].iter().cloned()).filter(|g| !g.text.is_empty()).collect();
    if s.get(m).is_some_and(|t| t.text == "<" || t.text == ">") && h.last().is_some_and(|t| re(r"^\d$", "").is_match(&t.text)) {
        h.pop();
    }
    if h.iter().any(|g| g.kind != K::Literal) {
        return None;
    }
    let b = word == "pushd" || h.iter().any(|g| g.text.eq_ignore_ascii_case("/d"));
    let y = h.iter().filter(|g| !g.text.starts_with('/')).map(|g| g.text.replace('"', "")).collect::<Vec<_>>().join(" ").trim().to_string();
    (b && re(r"^(?:[A-Za-z]:[\\/]|%)", "").is_match(&y)).then_some(y)
}

const DEPTH: usize = 8;

fn walk(e: &[Tok], s: &mut CdState, o: bool, c: &mut Escapes, m: usize) {
    let (mut h, mut b, mut y) = (true, "none", false);
    let mut g = 0;
    while g < e.len() {
        let r = e[g].clone();
        if r.sep {
            if r.text == "<" || r.text == ">" {
                g = past_redirect(e, g);
            } else {
                h = true;
                b = "none";
                y = r.text == "|";
                if y {
                    s.target = None;
                }
            }
            g += 1;
            continue;
        }
        if re(r"^\d$", "").is_match(&r.text) && e.get(g + 1).is_some_and(|t| t.text == "<" || t.text == ">") {
            g += 1;
            continue;
        }
        if b == "condition" {
            let l = r.text.to_lowercase();
            if l == "/i" || l == "not" {
                g += 1;
                continue;
            }
            b = if l == "exist" || l == "defined" { "operand" } else { "none" };
            g += 1;
            continue;
        }
        if b == "operand" {
            b = "none";
            h = true;
            g += 1;
            continue;
        }
        if !h {
            g += 1;
            continue;
        }
        let word = r.text.trim_start_matches('@').to_string();
        if !o && (r.kind == K::Unknown || re(r#"^(?:(?:cd|chdir|pushd|popd)(?=$|[.:\\/+[\]",;=])|[a-z]:$)"#, "i").is_match(&word)) {
            s.seen = true;
            s.target = if y || r.kind == K::Unknown { None } else { cd_target(&Tok { text: word.clone(), ..r.clone() }, e, g + 1) };
        }
        if r.kind != K::Unknown {
            let l = word.to_lowercase();
            if l == "call" || l.is_empty() {
                g += 1;
                continue;
            }
            if re(r"^start(?=$|/)", "").is_match(&l) && m < DEPTH {
                let w = command_end(e, g + 1, e.len());
                let v = l.get(5..).is_some_and(|x| x.contains("/d"));
                let mut inner = if v { CdState { seen: true, target: None } } else { s.clone() };
                walk(&e[g + 1..w], &mut inner, true, c, m + 1);
                g = w;
                h = false;
                continue;
            }
            if o && l.starts_with("/d") {
                s.seen = true;
                s.target = None;
            }
            if l == "if" {
                b = "condition";
                h = false;
                g += 1;
                continue;
            }
            if is_cmd(&word.replace('"', "")) {
                let mut w = g + 1;
                while w < e.len() && !re(r"^/[ckr]$", "i").is_match(&e[w].text) {
                    let next = command_end(e, w, w + 1);
                    if next == w {
                        break;
                    }
                    w = next;
                }
                let v = w < e.len() && !e[w].sep;
                if v && m >= DEPTH {
                    g = w + 1;
                    h = true;
                    continue;
                }
                let i = command_end(e, w, e.len());
                if v && w + 1 < i {
                    let mut inner_toks: Vec<Tok> = e[w + 1..i].to_vec();
                    if inner_toks[0].text.starts_with('"') {
                        let mut chars: Vec<Ch> = inner_toks.iter().flat_map(|q| format!(" {}", q.text).chars().map(|ch| Ch { ch, kind: q.kind }).collect::<Vec<_>>()).collect();
                        chars.drain(0..2.min(chars.len()));
                        if let Some(last) = chars.iter().rposition(|q| q.ch == '"') {
                            chars.remove(last);
                        }
                        inner_toks = cmd_tokens(&chars);
                    }
                    let mut inner = s.clone();
                    walk(&inner_toks, &mut inner, false, c, m + 1);
                }
                g = i;
                h = false;
                continue;
            }
        }
        h = o;
        let verb = if r.kind == K::Unknown { None } else { re(r#"^(rd|rmdir|del|erase)(?=$|[.:\\/+[\]",;=])"#, "i").captures(&word).map(|c| (c[0].len(), c[1].to_lowercase())) };
        let Some((verb_len, verb)) = verb else {
            g += 1;
            continue;
        };
        let mut ops: Vec<Tok> = Vec::new();
        let rest = &word[verb_len..];
        if !rest.is_empty() {
            ops.push(Tok { text: rest.to_string(), ..r.clone() });
        }
        let mut l = g + 1;
        while l < e.len() {
            let w = &e[l];
            if !w.sep {
                ops.push(w.clone());
                g = l;
                l += 1;
                continue;
            }
            if w.text != "<" && w.text != ">" {
                break;
            }
            if ops.last().is_some_and(|t| re(r"^\d$", "").is_match(&t.text)) {
                ops.pop();
            }
            l = past_redirect(e, l);
            g = l;
            l += 1;
        }
        for op in ops {
            if op.kind == K::Unknown || op.text.starts_with('/') {
                continue;
            }
            let w = op.text.replace('"', "").trim().to_string();
            if w.is_empty() {
                continue;
            }
            let views: Vec<(String, Option<String>)> = if op.kind == K::Expands {
                vec![emptied(&w, &|x| c.every_copy_escaped(x)), emptied(&w, &|x| c.some_copy_escaped(x))]
            } else {
                vec![(w.clone(), None)]
            };
            for (i, (view, prefix)) in views.iter().enumerate() {
                if i > 0 && *view == views[0].0 {
                    continue;
                }
                c.operands.push(Operand { verb: verb.clone(), text: w.clone(), emptied: prefix.clone().map(|p| (view.clone(), p)), after_cd: s.seen, cd_target: s.target.clone() });
            }
        }
        g += 1;
    }
}

fn wildcard_folder(e: &str) -> String {
    let s = e.trim_end_matches(['\\', '/']).len();
    let o = e[..s].trim_end_matches(['*', '?', '.']).len();
    let c = &e[o..s];
    let at_segment = o == 0 || e[..o].ends_with(['\\', '/']);
    if !at_segment || !c.contains(['*', '?']) {
        return e.to_string();
    }
    if o == 0 { ".".into() } else { e[..o].to_string() }
}

fn device_drive(e: &str) -> String {
    match re(r"^[\\/]{2}(?:[?.][\\/]([A-Za-z]):|(?:localhost|127\.0\.0\.1)[\\/]([A-Za-z])\$)(?=$|[\\/])", "i").captures(e) {
        None => e.to_string(),
        Some(n) => {
            let letter = n.get(1).or_else(|| n.get(2)).map(|m| m.as_str()).unwrap_or_default();
            let t = &e[n.get(0).unwrap().end()..];
            format!("{letter}:{}", if t.is_empty() { "\\" } else { t })
        }
    }
}

struct Target {
    path: String,
    quotable: bool,
    via_cd: Option<String>,
}

fn protected_target(e: &str, cwd: &str, after_cd: bool, cd: Option<&str>, ctx: &Ctx) -> Option<Target> {
    let h = wildcard_folder(&device_drive(e));
    if protected(&h, ctx) {
        return Some(Target { path: h, quotable: true, via_cd: None });
    }
    let b = after_cd && !re(r"^(?:[A-Za-z]:)?[\\/]", "").is_match(&h);
    if !super::classify::unc(&h) && !b {
        if let Some(y) = critical_resolved(&h, cwd, ctx) {
            return Some(Target { path: y, quotable: true, via_cd: None });
        }
    }
    if let Some(c) = cd.filter(|_| b && !re(r"^[A-Za-z]:", "").is_match(&h)) {
        let mut seen: Vec<String> = Vec::new();
        for y in [c.to_string(), cmd_vars(c)] {
            if seen.contains(&y) {
                continue;
            }
            seen.push(y.clone());
            if !re(r"^[A-Za-z]:[\\/]", "").is_match(&y) {
                continue;
            }
            let g = win32_resolve(&y, &h);
            if protected(&g, ctx) {
                return Some(Target { path: g, quotable: y == c, via_cd: Some(c.to_string()) });
            }
        }
    }
    None
}

fn win32_resolve(base: &str, rel: &str) -> String {
    let (drive, rest) = base.split_at(2);
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split(['/', '\\']).chain(rel.split(['/', '\\'])) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("{drive}\\{}", parts.join("\\"))
}

fn cmd_removal_check_on() -> bool {
    if crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_POWERSHELL_CMD_RM_DENY") {
        return false;
    }
    crate::config::growthbook_payload("tengu_curious_lake") != Some(serde_json::Value::Bool(false))
}

fn cmd_removal(e: &Element, cwd: &str, after_cd: bool, ctx: &Ctx) -> Option<Decision> {
    if !cmd_removal_check_on() {
        return None;
    }
    let line = cmd_line(e)?;
    let mut esc = Escapes { text: &e.text, operands: Vec::new() };
    walk(&cmd_tokens(&line), &mut CdState { seen: false, target: None }, false, &mut esc, 0);
    for op in &esc.operands {
        if op.emptied.as_ref().is_some_and(|(_, p)| p.is_empty()) {
            continue;
        }
        let view = op.emptied.as_ref().map(|(v, _)| v.clone()).unwrap_or_else(|| op.text.clone());
        let mut tried: Vec<String> = Vec::new();
        for s in [view.clone(), cmd_vars(&view)] {
            if tried.contains(&s) {
                continue;
            }
            tried.push(s.clone());
            let Some(t) = protected_target(&s, cwd, after_cd || op.after_cd, op.cd_target.as_deref(), ctx) else { continue };
            let n = t.quotable && s == view;
            let l = t.via_cd.as_ref().map(|c| format!("after this line's cd to '{c}'"));
            let parts: Vec<String> = if n {
                [l, op.emptied.is_some().then(|| "if its variables are empty".to_string())].into_iter().flatten().collect()
            } else {
                [l, Some(format!("with cmd's %NAME% variables replaced{}", if op.emptied.is_some() { " and PowerShell's $ variables empty" } else { "" }))].into_iter().flatten().collect()
            };
            let v = parts.join(" and ");
            let b = &op.text;
            let message = if !n {
                format!("cmd's {} on '{b}' is blocked because, {v}, it targets a path that no command may remove: a drive root, a folder directly under one, or the home folder.", op.verb)
            } else if *b == t.path {
                format!("cmd's {} on '{}' is blocked because no command may remove that path.", op.verb, t.path)
            } else {
                format!("cmd's {} on '{b}' is blocked because{} it targets '{}', which no command may remove.", op.verb, if v.is_empty() { String::new() } else { format!(", {v},") }, t.path)
            };
            return Some(removal(b, Some(message)));
        }
    }
    None
}

const INLINE: &[(&str, &[&str])] = &[
    ("python", &["-c"]), ("node", &["-e", "--eval", "-p", "--print"]), ("nodejs", &["-e", "--eval", "-p", "--print"]), ("bun", &["-e", "--eval", "-p", "--print"]),
    ("perl", &["-e", "-E"]), ("ruby", &["-e"]), ("php", &["-r"]), ("bash", &["-c"]), ("sh", &["-c"]), ("zsh", &["-c"]), ("dash", &["-c"]), ("ksh", &["-c"]),
    ("lua", &["-e"]), ("luajit", &["-e"]), ("tsx", &["-e", "--eval", "-p", "--print"]), ("deno", &["eval"]), ("Rscript", &["-e"]), ("julia", &["-e", "-E"]), ("osascript", &["-e"]),
];

fn read_block_ask(e: &str, why: Option<Why>, blocked: Option<String>) -> Decision {
    let mut d = Decision::ask(format!("{e} names a path outside the working directories, which the read block does not allow without asking (permissions.blockReadsOutsideWorkingDirectories). Add the directory with /add-dir, or remove that setting."));
    d.blocked_path = blocked;
    d.why = why;
    d
}

fn computed(e: &str) -> Decision {
    let o = format!("{e} names a path that is computed at run time, which cannot be checked against the read block (permissions.blockReadsOutsideWorkingDirectories)");
    Decision::safety_ask(o)
}

fn jl(why: &Option<Why>) -> bool {
    matches!(why, Some(Why::Safety { breaker: Some("outsideReadsBlocked"), .. }))
}

fn other_program(e: &Element, cwd: &str, ctx: &Ctx, after_cd: bool) -> Option<Decision> {
    let m = tt(&e.name);
    let h = e.element_types.as_deref();
    let last = e.name.rsplit(['\\', '/']).next().unwrap_or(&e.name);
    let b = re(r"[\d.]+$", "").replace_all(&re(r"\.exe$", "i").replace_all(last, ""), "");
    let inline: Option<Vec<&str>> = INLINE.iter().find(|(n, _)| *n == b).map(|(_, f)| f.to_vec()).or_else(|| (b.to_lowercase() == "cmd").then(|| vec!["/c", "/k"]));
    if let Some(y) = inline {
        if e.args.iter().any(|r| {
            let lower = r.to_lowercase();
            y.iter().any(|s| lower == s.to_lowercase() || lower.starts_with(&format!("{}=", s.to_lowercase())))
        }) {
            return Some(unanalyzable(&format!("{m} runs inline code, which cannot be checked against the read block")));
        }
    }
    let mut g: Option<Decision> = None;
    for (r, arg) in e.args.iter().enumerate() {
        let kind = h.and_then(|h| h.get(r + 1)).copied();
        if kind.is_some_and(|k| k != "StringConstant" && k != "Parameter") {
            g.get_or_insert_with(|| computed(&m));
            continue;
        }
        if arg.is_empty() {
            continue;
        }
        let o = arg.find(':');
        let n = arg.find('=');
        let value = match (o, n) {
            (Some(o), _) if o > 0 && re(r"^[-/][A-Za-z]+$", "").is_match(&arg[..o]) => Some(arg[o + 1..].to_string()),
            (_, Some(n)) if n > 0 && re(r"^--?[A-Za-z][A-Za-z-]*$", "").is_match(&arg[..n]) => Some(arg[n + 1..].to_string()),
            _ => None,
        };
        if value.as_ref().is_some_and(|v| v.contains('$')) || super::classify::unc(arg) {
            g.get_or_insert_with(|| computed(&m));
            continue;
        }
        if value.is_none() && wqe(arg, kind) {
            continue;
        }
        let w = value.unwrap_or_else(|| arg.clone());
        if w.is_empty() {
            continue;
        }
        if w.starts_with('~') && w != "~" && !re(r"^~[\\/]", "").is_match(&w) {
            g.get_or_insert_with(|| computed(&m));
            continue;
        }
        let v = tilde(&w, &ctx.env.home);
        if after_cd && !perm::is_absolute(&v) {
            g.get_or_insert_with(|| computed(&m));
            continue;
        }
        let mut i = w.clone();
        if let Some(bi) = perm::glob_index(&v) {
            let x = &v[..bi];
            i = if x.ends_with(['\\', '/']) { x.to_string() } else { perm::host_dirname(x) };
        }
        let gg = tilde(&i, &ctx.env.home);
        if super::classify::unc(&gg) {
            g.get_or_insert_with(|| computed(&m));
            continue;
        }
        let ee = absolute(cwd, &gg);
        if !perm::dotdot_after_segment(&gg.replace('\\', "/")) && !std::path::Path::new(&ee).exists() {
            continue;
        }
        let q = we(&i, cwd, ctx, "read", false);
        if q.allowed {
            continue;
        }
        if matches!(q.why, Some(Why::Rule(_))) {
            return Some(Decision { message: format!("{m} targeting '{}' was blocked by a deny rule", q.resolved), ..Decision::new(Behavior::Deny, "", q.why) });
        }
        if jl(&q.why) {
            g.get_or_insert_with(|| read_block_ask(&m, q.why.clone(), unquoted(&i).then(|| q.resolved.clone())));
            continue;
        }
        g.get_or_insert_with(|| computed(&m));
    }
    g
}

fn unanalyzable(e: &str) -> Decision {
    let o = format!("{}; under the read block (permissions.blockReadsOutsideWorkingDirectories) a command the shell parser cannot analyze asks the person", e.strip_suffix('.').unwrap_or(e));
    Decision::safety_ask(o).with_suggestions(vec![])
}

fn link_with_value(e: &[String]) -> bool {
    let (mut s, mut o) = (false, false);
    for (c, arg) in e.iter().enumerate() {
        let h = arg.to_lowercase();
        let b = h.find(':');
        let y = match b { Some(b) if b > 0 => &h[..b], _ => &h[..] };
        let g = match b { Some(b) if b > 0 => h[b + 1..].to_string(), _ => e.get(c + 1).map(|x| x.to_lowercase()).unwrap_or_default() };
        if y.len() >= 2 && ("-itemtype".starts_with(y) || "-type".starts_with(y)) && re(r"link|junction", "").is_match(&g) {
            s = true;
        }
        if y.len() >= 2 && "-value".starts_with(y) {
            o = true;
        }
    }
    s && o
}

const READ_BLOCKED_WRITERS: &[&str] = &["copy-item", "move-item", "compress-archive", "expand-archive", "invoke-webrequest", "invoke-restmethod", "new-item"];

const NO_PIPED_PATH: &[&str] = &["get-childitem", "get-item", "get-itemproperty", "resolve-path", "convert-path", "get-filehash", "get-acl", "test-path"];

fn outside_message(cmd: &str, shown: &str, verb: &str, dirs: &str) -> String {
    format!("{cmd} targeting '{shown}' was blocked. For security, Claude Code may only {verb} files in the allowed working directories for this session: {dirs}.")
}

fn path_ask(cmd: &str, x: &str, op: &str, q: &Checked, ctx: &Ctx) -> Decision {
    let shown = if unquoted(x) { q.resolved.clone() } else { x.to_string() };
    let message = match &q.why {
        Some(Why::Other { reason, .. }) | Some(Why::Safety { reason, .. }) => reason.clone(),
        _ => outside_message(cmd, &shown, "access", &dirs_list(&ctx.dirs)),
    };
    if matches!(q.why, Some(Why::Rule(_))) {
        return Decision::new(Behavior::Deny, message, q.why.clone());
    }
    let mut he: Vec<serde_json::Value> = Vec::new();
    if !q.resolved.is_empty() && unquoted(x) {
        let dir = crate::bash_ast::suggest::directory_of(&q.resolved);
        if op == "read" {
            he.extend(crate::bash_ast::suggest::read_rule(&dir));
        } else {
            he.push(crate::bash_ast::suggest::add_directory(&dir));
        }
    }
    if unquoted(x) && (op == "write" || op == "create") && ctx.offer_accept_edits {
        he.push(crate::bash_ast::suggest::set_accept_edits());
    }
    let mut d = Decision::new(Behavior::Ask, message, q.why.clone()).with_suggestions(he);
    d.blocked_path = unquoted(x).then(|| q.resolved.clone());
    d
}

fn redirect_ask(target: &str, q: &Checked, ctx: &Ctx) -> Decision {
    let shown = if unquoted(target) { q.resolved.clone() } else { target.to_string() };
    let message = match &q.why {
        Some(Why::Other { reason, .. }) | Some(Why::Safety { reason, .. }) => reason.clone(),
        _ => format!("Output redirection to '{shown}' was blocked. For security, Claude Code may only write to files in the allowed working directories for this session: {}.", dirs_list(&ctx.dirs)),
    };
    if matches!(q.why, Some(Why::Rule(_))) {
        return Decision::new(Behavior::Deny, message, q.why.clone());
    }
    let suggestions = if unquoted(target) { vec![crate::bash_ast::suggest::add_directory(&crate::bash_ast::suggest::directory_of(&q.resolved))] } else { vec![] };
    let mut d = Decision::new(Behavior::Ask, message, q.why.clone()).with_suggestions(suggestions);
    d.blocked_path = unquoted(target).then(|| q.resolved.clone());
    d
}

fn deny_by_rule(cmd: &str, q: &Checked) -> Decision {
    Decision::new(Behavior::Deny, format!("{cmd} targeting '{}' was blocked by a deny rule", q.resolved), q.why.clone())
}

fn statement(e: &Statement, ctx: &Ctx, cd: bool) -> Decision {
    let c = ctx.env.cwd.clone();
    let (mut m, mut h): (Option<Decision>, Option<Decision>) = (None, None);
    let b = ctx.block_reads;
    let y = |s: &str, op: &str| b && (op == "read" || READ_BLOCKED_WRITERS.contains(&s));
    if cd {
        m = Some(Decision::new(Behavior::Ask, "Compound command changes working directory (Set-Location/Push-Location/Pop-Location/New-PSDrive) \u{2014} relative paths cannot be validated against the original cwd and require manual approval", Some(Why::Other { reason: "Compound command contains cd with path operation \u{2014} manual approval required to prevent path resolution bypass".into(), stands_for_deny_rules: false, miss: None })));
    }
    let (mut g, mut r, mut piped) = (false, None::<String>, false);
    for s in &e.commands {
        if s.element_type != "CommandAst" {
            g = true;
            r = Some(s.text.clone());
            continue;
        }
        let bound_ = bound(s);
        let (o, n, l, w) = (&bound_.paths, bound_.op, bound_.unvalidatable, bound_.optional_write);
        let i = tt(&s.name);
        let on_table = spec(&i).is_some();
        if let Some(d) = cmd_removal(s, &c, cd, ctx) {
            return d;
        }
        if b && !on_table {
            if let Some(x) = other_program(s, &c, ctx, cd) {
                if x.behavior == Behavior::Deny {
                    return x;
                }
                h.get_or_insert(x);
            }
        }
        if b && i == "new-item" && link_with_value(&s.args) {
            h.get_or_insert_with(|| computed(&i));
        }
        let ee = piped;
        if !NO_PIPED_PATH.contains(&i.as_str()) {
            piped = true;
        }
        if g {
            let x = tt(&s.name);
            if let Some(r) = &r {
                let mut q: Vec<String> = Vec::new();
                for j in [r.clone(), q4(r), o_re(r), n_we(r)] {
                    let push = |x: String, q: &mut Vec<String>| if !q.contains(&x) { q.push(x) };
                    push(j.clone(), &mut q);
                    if j.contains('`') {
                        push(jp(&j), &mut q);
                    }
                    if let Some(at) = j.find("::") {
                        let f = j[at + 2..].to_string();
                        if f.contains('`') {
                            push(jp(&f), &mut q);
                        }
                        push(f, &mut q);
                    }
                }
                for j in q {
                    if let Some((resolved, code)) = deny_rule(&j, &c, ctx, n) {
                        return deny_by_rule(&x, &ruled(resolved, code));
                    }
                }
            }
            m.get_or_insert_with(|| Decision::ask(format!("{x} receives its path from a pipeline expression source that cannot be statically validated and requires manual approval")));
            if y(&i, n) {
                h.get_or_insert_with(|| computed(&i));
            }
        }
        if l {
            m.get_or_insert_with(|| Decision::ask(format!("{} uses a parameter or complex path expression (array literal, subexpression, unknown parameter, etc.) that cannot be statically validated and requires manual approval", tt(&s.name))));
            if y(&i, n) {
                h.get_or_insert_with(|| computed(&i));
            }
        }
        if n != "read" && !w && o.is_empty() && on_table {
            m.get_or_insert_with(|| Decision::ask(format!("{i} is a write operation but no target path could be determined; requires manual approval")));
            continue;
        }
        if ee && on_table {
            m.get_or_insert_with(|| Decision::ask(format!("{i} may receive a path from an upstream pipeline command whose output cannot be statically validated and requires manual approval")));
            if y(&i, n) {
                h.get_or_insert_with(|| computed(&i));
            }
        }
        let q = i == "remove-item";
        if q && s.args.iter().any(|a| {
            let j = if a.is_empty() { a.to_lowercase() } else { format!("-{}", &a[a.chars().next().unwrap().len_utf8()..]).to_lowercase() };
            let z = j.split(':').next().unwrap_or("");
            z.len() >= 2 && "-recurse".starts_with(z)
        }) {
            let fold = |x: &str| x.to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s");
            let qq = fold(&c);
            for j in o {
                let f = tilde(&je(j), &ctx.env.home).replace('\\', "/");
                let z = perm::resolve(&c, &f);
                let se = fold(&z);
                if se == qq || qq.starts_with(&format!("{se}/")) || qq.starts_with(&format!("{se}\\")) {
                    m.get_or_insert_with(|| Decision::ask(format!("Remove-Item -Recurse targeting '{j}' would delete the working directory including .git and .claude \u{2014} requires manual approval")));
                    break;
                }
            }
        }
        if cd && y(&i, n) && o.iter().any(|x| !perm::is_absolute(&tilde(x, &ctx.env.home))) {
            h.get_or_insert_with(|| computed(&i));
        }
        for x in o {
            if q && protected(x, ctx) {
                return removal(x, None);
            }
            let checked = we(x, &c, ctx, n, false);
            if n != "read" && y(&i, n) {
                let z = we(x, &c, ctx, "read", false);
                if !z.allowed && matches!(z.why, Some(Why::Rule(_))) {
                    return deny_by_rule(&i, &z);
                }
                if !z.allowed && jl(&z.why) {
                    h.get_or_insert_with(|| read_block_ask(&i, z.why.clone(), unquoted(x).then(|| z.resolved.clone())));
                }
            }
            if q && critical(&checked.resolved, ctx) {
                return removal(&checked.resolved, None);
            }
            if q {
                if let Some(z) = critical_resolved(x, &c, ctx) {
                    return removal(&z, None);
                }
            }
            if !checked.allowed {
                let d = path_ask(&tt(&s.name), x, n, &checked, ctx);
                if d.behavior == Behavior::Deny {
                    return d;
                }
                if jl(&checked.why) {
                    h.get_or_insert(d.clone());
                }
                m.get_or_insert(d);
            }
        }
    }
    for s in e.nested_commands.iter().flatten() {
        let bound_ = bound(s);
        let (o, n, l, w) = (&bound_.paths, bound_.op, bound_.unvalidatable, bound_.optional_write);
        let i = tt(&s.name);
        if let Some(d) = cmd_removal(s, &c, cd, ctx) {
            return d;
        }
        if l {
            m.get_or_insert_with(|| Decision::ask(format!("{i} uses a parameter or complex path expression (array literal, subexpression, unknown parameter, etc.) that cannot be statically validated and requires manual approval")));
            if y(&i, n) {
                h.get_or_insert_with(|| computed(&i));
            }
        }
        if n != "read" && !w && o.is_empty() && spec(&i).is_some() {
            m.get_or_insert_with(|| Decision::ask(format!("{i} is a write operation but no target path could be determined; requires manual approval")));
            continue;
        }
        let gg = i == "remove-item";
        for ee in o {
            if gg && protected(ee, ctx) {
                return removal(ee, None);
            }
            let checked = we(ee, &c, ctx, n, false);
            if n != "read" && y(&i, n) {
                let j = we(ee, &c, ctx, "read", false);
                if !j.allowed && matches!(j.why, Some(Why::Rule(_))) {
                    return deny_by_rule(&i, &j);
                }
                if !j.allowed && jl(&j.why) {
                    h.get_or_insert_with(|| read_block_ask(&i, j.why.clone(), unquoted(ee).then(|| j.resolved.clone())));
                }
            }
            if gg && critical(&checked.resolved, ctx) {
                return removal(&checked.resolved, None);
            }
            if gg {
                if let Some(j) = critical_resolved(ee, &c, ctx) {
                    return removal(&j, None);
                }
            }
            if !checked.allowed {
                let d = path_ask(&i, ee, n, &checked, ctx);
                if d.behavior == Behavior::Deny {
                    return d;
                }
                if jl(&checked.why) {
                    h.get_or_insert(d.clone());
                }
                m.get_or_insert(d);
            }
        }
        if g {
            m.get_or_insert_with(|| Decision::ask(format!("{i} appears inside a control-flow or chain statement where piped expression sources cannot be statically validated and requires manual approval")));
        }
    }
    let redirects: Vec<&super::parse::Redirection> = e.nested_commands.iter().flatten().flat_map(|s| s.redirections.iter().flatten()).chain(e.redirections.iter()).collect();
    for r in redirects {
        if r.is_merging || r.target.is_empty() || is_null_target(&r.target) {
            continue;
        }
        let checked = we(&r.target, &c, ctx, "create", false);
        if !checked.allowed {
            let d = redirect_ask(&r.target, &checked, ctx);
            if d.behavior == Behavior::Deny {
                return d;
            }
            m.get_or_insert(d);
        }
    }
    h.or(m).unwrap_or_else(|| Decision::pass_message("All path constraints validated successfully"))
}

pub(crate) fn validate(s: &Parsed, ctx: &Ctx, cd: bool) -> Decision {
    if !s.valid {
        return Decision::pass_message("Cannot validate paths for unparsed command");
    }
    let (mut m, mut h): (Option<Decision>, Option<Decision>) = (None, None);
    for b in &s.statements {
        if b.commands.iter().chain(b.nested_commands.iter().flatten()).any(|c| c.args.iter().any(|a| a.contains('\0'))) {
            let r = "This command was not run: a path in it contains a null character, which file names cannot contain. Remove it, or, if the value is not a path, pass it as a named parameter such as -Value or -Pattern.";
            return Decision::new(Behavior::Deny, r, Some(Why::Other { reason: r.into(), stands_for_deny_rules: true, miss: None }));
        }
        let y = statement(b, ctx, cd);
        if y.behavior == Behavior::Deny {
            return y;
        }
        if y.behavior == Behavior::Ask {
            if jl(&y.why) {
                h.get_or_insert(y.clone());
            }
            m.get_or_insert(y);
        }
    }
    h.or(m).unwrap_or_else(|| Decision::pass_message("All path constraints validated successfully"))
}

const MODE_WRITERS: &[&str] = &["set-content", "add-content", "remove-item", "clear-content"];

fn mode_writer(e: &str) -> bool {
    MODE_WRITERS.contains(&tt(e).as_str())
}

pub(crate) fn mode_check(command: &str, s: &Parsed, ctx: &Ctx) -> Decision {
    let pass = Decision::pass_message;
    if ctx.mode == "bypassPermissions" || ctx.mode == "dontAsk" {
        return pass("Mode is handled in main permission flow");
    }
    if ctx.mode != "acceptEdits" {
        return pass("No mode-specific validation required");
    }
    if !s.valid {
        return pass("Cannot validate mode for unparsed command");
    }
    let c = super::classify::sbe(s);
    if c.sub_expressions || c.script_blocks || c.member_invocations || c.splatting || c.assignments || c.stop_parsing || c.expandable_strings {
        return pass("Command contains subexpressions, script blocks, or member invocations that require approval");
    }
    let all: Vec<&Element> = s.statements.iter().flat_map(|st| st.commands.iter().chain(st.nested_commands.iter().flatten())).collect();
    if all.iter().any(|y| ro::soo(y) && y.typed_args.as_ref().is_some_and(|t| t.iter().any(|a| ro::k2o(a)))) {
        return pass("This command needs approval: an argument starts with an en dash, em dash or horizontal bar, and a program may not read that as a normal dash.");
    }
    let m = &s.statements;
    if m.is_empty() {
        return pass("No commands found to validate for acceptEdits mode");
    }
    let h: usize = m.iter().map(|y| y.commands.len()).sum();
    if m.iter().any(|y| y.commands.iter().any(|g| g.element_type == "CommandAst" && super::classify::makes_link(g))) {
        return pass("Command creates a filesystem link (New-Item -ItemType SymbolicLink/Junction/HardLink) \u{2014} cannot auto-allow because later path validation cannot follow just-created links");
    }
    if h > 1 {
        let cmds = m.iter().flat_map(|r| r.commands.iter()).filter(|c| c.element_type == "CommandAst");
        let (mut moves, mut writes) = (false, false);
        for c in cmds {
            moves |= ro::changes_directory(&c.name);
            writes |= mode_writer(&c.name);
        }
        if moves && writes {
            return pass("Compound command contains a directory-changing command (Set-Location/Push-Location/Pop-Location) with a write operation \u{2014} cannot auto-allow because path validation uses stale cwd");
        }
    }
    let cwd = ctx.env.cwd.clone();
    for y in m {
        for g in &y.commands {
            if g.element_type != "CommandAst" {
                return pass(&format!("Pipeline contains expression source ({}) that cannot be statically validated", g.element_type));
            }
            if g.name_type == "application" {
                return pass(&format!("Command '{}' resolved from a path-like name and requires approval", g.name));
            }
            if let Some(types) = &g.element_types {
                for (r, k) in types.iter().enumerate().skip(1) {
                    if *k != "StringConstant" && *k != "Parameter" {
                        return pass(&format!("Command argument has unvalidatable type ({k}) \u{2014} variable paths cannot be statically resolved"));
                    }
                    if *k == "Parameter" {
                        let arg = g.args.get(r - 1).map(String::as_str).unwrap_or("");
                        if let Some(o) = arg.find(':').filter(|o| *o > 0) {
                            if arg[o + 1..].contains(['$', '(', '@', '{', '[']) {
                                return pass("Colon-bound parameter contains an expression that cannot be statically validated");
                            }
                        }
                    }
                }
            }
            if ro::roo(&g.args, g.element_types.as_deref(), true) || ro::ooo(&g.args, g.element_types.as_deref(), true) {
                return pass(&format!("Variable-writing or ActionPreference argument in '{}' requires approval", g.name));
            }
            if ro::is_sink(&g.name) && g.args.is_empty() {
                continue;
            }
            if ro::safe_formatter(g, &cwd) {
                continue;
            }
            if !mode_writer(&g.name) {
                return pass(&format!("No mode-specific handling for '{}' in acceptEdits mode", g.name));
            }
            if ro::kde(g) {
                return pass(&format!("Arguments in '{}' cannot be statically validated in acceptEdits mode", g.name));
            }
        }
        for g in y.nested_commands.iter().flatten() {
            if g.element_type != "CommandAst" {
                return pass(&format!("Nested expression element ({}) cannot be statically validated", g.element_type));
            }
            if g.name_type == "application" {
                return pass(&format!("Nested command '{}' resolved from a path-like name and requires approval", g.name));
            }
            if ro::roo(&g.args, g.element_types.as_deref(), true) || ro::ooo(&g.args, g.element_types.as_deref(), true) {
                return pass(&format!("Variable-writing or ActionPreference argument in nested '{}' requires approval", g.name));
            }
            if ro::is_sink(&g.name) && g.args.is_empty() {
                continue;
            }
            if ro::safe_formatter(g, &cwd) {
                continue;
            }
            if !mode_writer(&g.name) {
                return pass(&format!("No mode-specific handling for '{}' in acceptEdits mode", g.name));
            }
            if ro::kde(g) {
                return pass(&format!("Arguments in nested '{}' cannot be statically validated in acceptEdits mode", g.name));
            }
        }
    }
    let _ = command;
    Decision::new(Behavior::Allow, "", Some(Why::Mode("acceptEdits")))
}

fn fold_path(e: &str) -> String {
    crate::unicode_norm::nfc(&e.to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s")).replace('\u{3c2}', "\u{3c3}")
}

fn own_folder_dropped(e: &str, cwd: &str) -> String {
    if !e.starts_with("../") {
        return e.to_string();
    }
    let s = fold_path(&perm::basename(cwd));
    if s.is_empty() {
        return e.to_string();
    }
    let o = format!("../{s}/");
    let mut c = e;
    while let Some(rest) = c.strip_prefix(&o) {
        c = rest;
    }
    if c == format!("../{s}") {
        return ".".into();
    }
    c.to_string()
}

fn spelled(e: &str, s: fn(&str) -> String, home: &str) -> String {
    let mut o = be(e).to_string();
    if o.chars().next().is_some_and(|c| is_dash(c) || c == '/') {
        if let Some(m) = o.get(1..).and_then(|r| r.find(':')).map(|m| m + 1) {
            o = be(&o[m + 1..]).to_string();
        }
    }
    o = jp(&s(&o));
    o = re(r"^(?:[A-Za-z0-9_.]+\\){0,3}FileSystem::", "i").replace_all(&o, "");
    o = re(r"^[A-Za-z]:(?![/\\])", "").replace_all(&o, "./");
    o = o.replace('\\', "/");
    if o == "~" || o.starts_with("~/") {
        o = format!("{home}{}", &o[1..]).replace('\\', "/");
    }
    let mut drive = String::new();
    if re(r"^[A-Za-z]:/", "").is_match(&o) {
        drive = o[..2].to_string();
        o = o[2..].to_string();
    }
    o = o.split('/').map(|m| if m.is_empty() { String::new() } else { let v = voe(m); if v.is_empty() { ".".into() } else { v } }).collect::<Vec<_>>().join("/");
    o = node_posix_normalize(&o);
    if !drive.is_empty() {
        o = format!("{drive}{o}");
    }
    o.strip_prefix("./").map(str::to_string).unwrap_or(o)
}

fn node_posix_normalize(e: &str) -> String {
    if e.is_empty() {
        return ".".into();
    }
    let abs = e.starts_with('/');
    let trailing = e.ends_with('/');
    let mut out: Vec<&str> = Vec::new();
    for seg in e.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !abs {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    let mut joined = out.join("/");
    if joined.is_empty() && !abs {
        joined = ".".into();
    }
    if trailing && !joined.is_empty() {
        joined.push('/');
    }
    if abs { format!("/{joined}") } else { joined }
}

fn spellings(e: &str, home: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for f in [(|x: &str| x.to_string()) as fn(&str) -> String, q4, o_re, n_we] {
        let s = spelled(e, f, home);
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

fn relative_to_cwd(e: &str, cwd: &str) -> Option<String> {
    let c = perm::resolve(cwd, e);
    let (m, _) = perm::realpath(&c);
    let (h, _) = perm::realpath(cwd);
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let b = if h.ends_with(sep) { h.clone() } else { format!("{h}{sep}") };
    let (y, g, r) = (fold_path(&m), fold_path(&h), fold_path(&b));
    if y == g {
        return Some(".".into());
    }
    y.strip_prefix(&r).map(|rest| rest.replace('\\', "/"))
}

fn git_internal_name(e: &str) -> bool {
    if e == "head" || e == ".git" || e.starts_with(".git/") || re(r"^git~\d+($|/)", "").is_match(e) {
        return true;
    }
    ["objects", "refs", "hooks"].iter().any(|s| e == *s || e.starts_with(&format!("{s}/")))
}

fn dot_git_name(e: &str) -> bool {
    e == ".git" || e.starts_with(".git/") || re(r"^git~\d+($|/)", "").is_match(e)
}

fn names(e: &str, ctx: &Ctx, test: fn(&str) -> bool) -> bool {
    let cwd = &ctx.env.cwd;
    spellings(e, &ctx.env.home).iter().any(|s| test(&own_folder_dropped(&fold_path(s), cwd)) || relative_to_cwd(s, cwd).is_some_and(|c| test(&c)))
}

pub(crate) fn git_internal(e: &str, ctx: &Ctx) -> bool {
    names(e, ctx, git_internal_name)
}

pub(crate) fn dot_git(e: &str, ctx: &Ctx) -> bool {
    names(e, ctx, dot_git_name)
}

fn wild(e: &str) -> bool {
    e.contains(['*', '?', '[', ']', '$'])
}

fn names_cwd_or_parent(e: &str, ctx: &Ctx) -> bool {
    let cwd = &ctx.env.cwd;
    let c = perm::resolve(cwd, e);
    let m = if super::classify::unc(&c) { c.clone() } else { perm::realpath(&c).0 };
    let (h, _) = perm::realpath(cwd);
    let b = fold_path(&m);
    if fold_path(&h) == b {
        return true;
    }
    let (y, _) = perm::realpath(&ctx.root);
    if !perm::within(&h, &y) {
        return false;
    }
    let r = fold_path(&y);
    let mut cur = h;
    loop {
        if fold_path(&cur) == b {
            return true;
        }
        let up = perm::host_dirname(&cur);
        if fold_path(&cur) == r || up == cur {
            return false;
        }
        cur = up;
    }
}

pub(crate) fn copy_targets_git(e: &[String], piped: bool, ctx: &Ctx) -> bool {
    let home = ctx.env.home.clone();
    let (mut o, mut cc, mut m, mut h, mut b, mut y): (Vec<String>, Vec<String>, Option<String>, bool, bool, Vec<String>) = (vec![], vec![], None, false, false, vec![]);
    let mut i = 0;
    while i < e.len() {
        let n = be(&e[i]).to_string();
        if n.is_empty() || !n.chars().next().is_some_and(is_dash) {
            cc.push(e[i].clone());
            i += 1;
            continue;
        }
        let first = n.chars().next().unwrap().len_utf8();
        let colon = n.get(1..).and_then(|r| r.find(':')).map(|l| l + 1);
        let w = match colon { Some(l) => n[first..l].to_lowercase(), None => n[first..].to_lowercase() };
        let v = colon.map(|l| n[l + 1..].to_string());
        if w.is_empty() {
            return true;
        }
        let dest = "destination".starts_with(&w);
        let literal = ["pspath", "lp"].contains(&w.as_str()) || "literalpath".starts_with(&w);
        let path = literal || ["path", "literalpath"].iter().any(|j| j.starts_with(&w));
        let switch = ["cf", "wi", "vb", "db", "usetx"].contains(&w.as_str()) || ["container", "force", "passthru", "recurse", "whatif", "confirm", "usetransaction", "verbose", "debug"].iter().any(|j| j.starts_with(&w));
        let other = ["ea", "ev", "wa", "wv", "infa", "iv", "proga", "ov", "ob", "pv"].contains(&w.as_str()) || ["filter", "include", "exclude", "credential", "fromsession", "tosession", "erroraction", "errorvariable", "warningaction", "warningvariable", "informationaction", "informationvariable", "progressaction", "outvariable", "outbuffer", "pipelinevariable"].iter().any(|j| j.starts_with(&w));
        if [dest, path, switch, other].iter().filter(|x| **x).count() != 1 {
            return true;
        }
        if switch {
            if "container".starts_with(&w) {
                if let Some(v) = &v {
                    let j = be(v);
                    if ![q4(j), o_re(j), n_we(j)].iter().all(|z| re(r"^\$true$", "i").is_match(z.trim())) {
                        b = true;
                    }
                }
            }
            i += 1;
            continue;
        }
        let q = match v {
            Some(v) => Some(v),
            None => {
                i += 1;
                e.get(i).cloned()
            }
        };
        let Some(q) = q else {
            i += 1;
            continue;
        };
        if dest {
            m = Some(q);
        } else if path {
            h = true;
            if literal {
                y.extend(q.split(',').map(str::to_string));
            } else {
                o.extend(q.split(',').map(str::to_string));
            }
        }
        i += 1;
    }
    let g = (if h { 0 } else { 1 }) + usize::from(m.is_none());
    if cc.len() > g {
        return true;
    }
    let mut r: Option<String> = None;
    let mut at = 0;
    if !h && at < cc.len() {
        o.extend(cc[at].split(',').map(str::to_string));
        at += 1;
    }
    if m.is_none() && at < cc.len() {
        r = Some(cc[at].clone());
    }
    if o.is_empty() && y.is_empty() && !piped {
        return false;
    }
    if let Some(s) = m.or(r) {
        let spelled_: Vec<String> = spellings(&s, &home).into_iter().map(|n| if n.is_empty() { ".".into() } else { n }).collect();
        if spelled_.iter().any(|x| wild(x)) {
            return true;
        }
        if !spelled_.iter().any(|x| names_cwd_or_parent(x, ctx)) {
            return false;
        }
    }
    if b || piped {
        return true;
    }
    for (literal, list) in [(false, &o), (true, &y)] {
        for l in list {
            for w in spellings(l, &home) {
                let v = if w.is_empty() { ".".to_string() } else { w };
                if if literal { v.contains('$') } else { wild(&v) } {
                    return true;
                }
                let base = perm::basename(&v);
                if base == "." || base == ".." || v == "." || v == ".." {
                    return true;
                }
                if git_internal(&base, ctx) {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn native_reads(e: &Element, ctx: &Ctx) -> Option<String> {
    let o = cfg!(windows);
    let c = ctx.env.cwd.clone();
    let m = re(r"\.(?:exe|com|cmd)$", "").replace_all(&e.name.to_lowercase(), "");
    let h: Vec<String> = e.typed_args.as_ref().unwrap_or(&e.args).iter().map(|s| s.split('\0').next().unwrap_or("").to_string()).collect();
    let b = if m == "git" { h.iter().any(|s| re(r"^(?:diff|grep|blame|ls-files)$", "i").is_match(s)) } else { re(r"^(?:findstr|tree|where|ls|cat)$", "").is_match(&m) };
    if !o && e.has_bare_wildcard && (b || ro::pct(e, &c, false)) {
        return Some("gets file names in place of a wildcard, and may read one as an option. Quote the whole word to pass it as written".into());
    }
    if !b {
        return None;
    }
    let types = e.element_types.as_deref();
    if h.iter().enumerate().any(|(i, s)| match types.and_then(|t| t.get(i + 1)).copied() {
        Some("Parameter") => s.contains(':'),
        Some("StringConstant") => false,
        _ => true,
    }) || h.iter().any(|s| re(r"^-\w{65}", "").is_match(s) || (o && (s.contains('"') || (m != "git" && s.chars().any(|c| (c as u32) > 0x7f) && crate::unicode_norm::nfkc(s).contains("..")) || (m == "where" && re(r"^/\w{2}", "").is_match(s)))))
    {
        return Some("has an argument that it may receive in another form".into());
    }
    if m == "git" && h.iter().any(|s| re(r"^(?:--ignore-revs|--exclude-[fp]|-\w*X|:[!^]*/|:\(.*top)", "s").is_match(s) || (h.iter().any(|x| x == "blame") && re(r"^(?:--con|-\w*S)", "").is_match(s))) && crate::bash_guards::worktree::paths::git_root(&c).is_some_and(|top| top != c) {
        return Some("opens a file from the repository's top folder, which is not the current one".into());
    }
    if h.iter().any(|s| {
        if m == "findstr" {
            (re(r"^[-/]\w*d:", "i").is_match(s) && h.len() > 2) || re(r"^[-/]\w*f:", "i").is_match(s) || (o && re(r"^[^:]*[\x80-\uffff]", "").is_match(s) && re(r"^[-/\p{P}\p{S} ][\w\x80-\u2fff]*[DFGdfg\x80-\u2fff][:\x80-\uffff]", "").is_match(&crate::unicode_norm::nfkd(s)))
        } else {
            re(r"^--exclude-p(?![\w-]*=[^\\/]*$)", "s").is_match(s)
        }
    }) {
        return Some("opens its files from other folders than the current one".into());
    }
    let g: Option<usize> = if m == "git" && h.first().map(String::as_str) == Some("grep") && !h.iter().any(|s| re(r"^-[^-]*[ef]", "").is_match(s)) {
        h.iter().enumerate().position(|(i, s)| i > 0 && (!re(r"^-.", "s").is_match(s) || re(r"^--(?:end-of-options)?$", "").is_match(h.get(i - 1).map(String::as_str).unwrap_or(""))))
    } else if m == "findstr" && !h.iter().any(|s| re(r"^[-/].*:", "s").is_match(s)) {
        h.iter().position(|s| !re(r"^[-/]", "").is_match(s))
    } else {
        None
    };
    let r = o && m != "git";
    let mut views: Vec<String> = Vec::new();
    for (i, s) in h.iter().enumerate() {
        if Some(i) == g || (m == "findstr" && re(r"^/c:", "i").is_match(s)) || (r && re(r"^/\w+$", "").is_match(s)) {
            continue;
        }
        let mut v = vec![s.clone(), re(r"^:(?:\([^)]*\)|[/!^]*:?)", "").replace_all(s, "")];
        if re(r"^[-/]", "").is_match(s) {
            v.push(re(r"^[^:=]*[:=]", "").replace_all(s, ""));
        }
        if let Some(letters) = re(r"^-(\w{1,64})", "").captures(s).and_then(|c| c.get(1)).map(|x| x.as_str().chars().count()) {
            for n in 0..letters {
                v.push(s.chars().skip(n + 2).collect());
            }
        }
        if m == "where" {
            v.push(re(r":[^:\\/]*$", "").replace_all(s, ""));
        }
        for x in v {
            if m == "git" {
                views.push(x);
            } else {
                views.push(x.clone());
                views.extend(x.split(';').map(str::to_string));
            }
        }
    }
    let mut seen: Vec<String> = Vec::new();
    for s in views {
        if seen.contains(&s) {
            continue;
        }
        seen.push(s.clone());
        let ov = if o { je(&s.replace('\\', "/")) } else { s.clone() };
        if s.is_empty() || s == "/dev/null" {
            continue;
        }
        if !perm::dotdot_after_segment(&ov) && !re(r"^~(?:/|$)", "").is_match(&ov) && !(o && re(r"^(?:[A-Za-z]:|[\\/]{2}|[\\/]\?\?)", "").is_match(&s)) && !(r && re(r"^(?:\$|\\[^\\/]*$)", "").is_match(&s)) {
            let base = if ov.starts_with('/') { std::path::Path::new(&c).ancestors().last().map(|p| p.display().to_string()).unwrap_or_else(|| "/".into()) } else { c.clone() };
            let first = ov.split('/').find(|x| !x.is_empty()).unwrap_or("");
            match std::fs::symlink_metadata(std::path::Path::new(&base).join(first)) {
                Ok(_) => {}
                Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput) || err.raw_os_error() == Some(libc_enametoolong()) => continue,
                Err(_) => {}
            }
        }
        if (!o && s.contains('\\')) || !we(&s, &c, ctx, "read", true).allowed {
            return Some("may read a path that is outside the allowed working directories or under a Read rule".into());
        }
    }
    None
}

fn libc_enametoolong() -> i32 {
    if cfg!(windows) { 206 } else if cfg!(target_os = "linux") { 36 } else { 63 }
}
