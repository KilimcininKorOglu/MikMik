use super::analyze::{display_placeholders, has_placeholder};
use super::jsre::{lre, uncached};
use super::perm::{self, Env, Perm, Reason, B};
use std::collections::{HashMap, HashSet};

pub fn env_flag(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|v| !v.is_empty())
}

pub fn sub(s: &str, a: usize, b: usize) -> &str {
    let b = b.min(s.len());
    let a = a.min(b);
    let mut a2 = a;
    while a2 < s.len() && !s.is_char_boundary(a2) {
        a2 += 1;
    }
    let mut b2 = b;
    while b2 > a2 && !s.is_char_boundary(b2) {
        b2 -= 1;
    }
    &s[a2..b2]
}

fn bytes(s: &str) -> &[u8] {
    s.as_bytes()
}

pub fn av(command: &str, message: String, tail: String, rule: &'static str) -> Perm {
    let mut p = Perm::new(B::Ask, message);
    p.reason = Some(Reason::Safety {
        reason: format!("Dangerous {command} operation {tail}"),
        approvable: false,
        breaker: Some("dangerousRemoval".into()),
        also: vec![],
        removal_rule: Some(rule),
    });
    p.suggestions = Some(vec![]);
    p
}

const GGT: &[&str] = &[
    "HOME", "USERPROFILE", "HOMEPATH", "HOMEDRIVE", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "APPDATA", "LOCALAPPDATA", "SYSTEMDRIVE",
    "SYSTEMROOT", "WINDIR", "PROGRAMFILES", "PROGRAMW6432", "PROGRAMDATA", "ALLUSERSPROFILE", "PUBLIC", "HOMESHARE", "XDG_RUNTIME_DIR", "PWD", "OLDPWD", "TMPDIR", "TMP", "TEMP",
];

fn ggt(n: &str) -> bool {
    GGT.contains(&n.to_uppercase().as_str())
}

const MGT: usize = 300;
const XPE: usize = 120;
const HGT: usize = 10_000;
const DCN: &str = "bin|boot|dev|etc|home|lib|lib32|lib64|libx32|media|mnt|opt|proc|root|run|sbin|srv|sys|tmp|usr|var|snap|nix|lost\\+found|private|cores|Applications|Library|System|Users|Volumes|Windows|ProgramData|cygdrive";

lre!(re_jvn, r#"^("?)\$(?:[A-Za-z_]\w*|[1-9@*!]|\{(?:[A-Za-z_]\w*|[1-9][0-9]*|[@*!])(?::?-)?\})\1\/+\*$"#, "");
lre!(re_var_sub, r#"\$(?:\{([A-Za-z_][A-Za-z0-9_]*|[0-9]+|[@*!])(?::?-(?:["']{2}|"?\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?"?)?)?\}|([A-Za-z_][A-Za-z0-9_]*|[0-9]+|[@*!]))"#, "");
lre!(re_nonvar, r"^(?:[0-9]+|[@*!])$", "");

pub fn jpe(e: &str, o: usize) -> Option<u8> {
    let b = bytes(e);
    let mut s: Option<u8> = None;
    let mut g = 0;
    while g < o.min(b.len()) {
        let h = b[g];
        if h == b'\\' && fj(b, g, s) {
            g += 2;
            continue;
        }
        match s {
            None => {
                if h == b'"' || h == b'\'' {
                    s = Some(h);
                }
            }
            Some(q) => {
                if h == q {
                    s = None;
                }
            }
        }
        g += 1;
    }
    s
}

fn fj(e: &[u8], o: usize, s: Option<u8>) -> bool {
    match s {
        Some(b'\'') => false,
        None => true,
        Some(_) => matches!(e.get(o + 1), Some(b'"' | b'\\' | b'$' | b'`')),
    }
}

pub fn f0e(info: &Hit, in_sub: bool) -> Perm {
    let command = info.command.as_str();
    let g = info.target.as_str();
    let h = info.invocation.as_str();
    let mut r: Vec<String> = Vec::new();
    struct Rep {
        name: String,
        written: String,
        guarded: String,
    }
    let mut a: Vec<Rep> = Vec::new();
    let caps = re_var_sub().captures_all(g);
    let mut u = String::new();
    let mut last = 0;
    for m in &caps {
        let (s0, e0) = m[0].unwrap();
        let grp = |i: usize| m.get(i).copied().flatten().map(|(a, b)| sub(g, a, b).to_string());
        let ve = sub(g, s0, e0).to_string();
        let st = grp(1).or_else(|| grp(3)).unwrap_or_default();
        r.push(st.clone());
        let mut kt = format!("${{{st}:?}}");
        if let Some(j) = grp(2) {
            r.push(j.clone());
            kt = format!("${{{st}:-${{{j}:?}}}}");
        }
        if jpe(g, s0).is_none() {
            kt = format!("\"{kt}\"");
        }
        u.push_str(sub(g, last, s0));
        u.push_str(&kt);
        last = e0;
        a.push(Rep { name: st, written: ve, guarded: kt });
    }
    u.push_str(sub(g, last, g.len()));
    let mut z: Vec<String> = Vec::new();
    for x in &r {
        if !z.contains(x) {
            z.push(x.clone());
        }
    }
    if z.is_empty() {
        z.push("VAR".into());
    }
    let zs = z.iter().map(|v| format!("${v}")).collect::<Vec<_>>().join(" or ");
    let te = |ve: bool| -> String {
        let qe = if ve { "`" } else { "" };
        if let Some(root) = &info.root_child {
            if info.reparsed {
                return if ve {
                    format!("use a literal absolute path: when {zs} is empty this {command} removes /{root}, and the {command} is parsed again before it runs (it is inside a quoted string or after eval), so a pasted guard's quotes would not protect it")
                } else {
                    format!("use a literal path: when {zs} is empty this removes /{root}, and the {command} is parsed again before it runs")
                };
            }
            return if ve {
                format!("rewrite it as {qe}{u}{qe}, which makes the shell stop with an error instead of removing /{root} when {zs} is unset or empty (it is not set in the environment this command inherits), or use a literal absolute path")
            } else {
                format!("rewrite it as {u} or use a literal path: when {zs} is empty this removes /{root}")
            };
        }
        let je = z.iter().filter(|k| ggt(k)).map(|k| format!("${k}")).collect::<Vec<_>>().join(" or ");
        if !je.is_empty() {
            return if ve {
                format!("use a literal absolute path: {je} is normally set, so a guard on it would not stop this {command}")
            } else {
                format!("use a literal path: {je} is normally set, so a guard would not stop this")
            };
        }
        let ze: Vec<&String> = z.iter().filter(|k| re_nonvar().is_match(k)).collect();
        if !ze.is_empty() {
            let kt = a
                .iter()
                .filter(|l| !re_nonvar().is_match(&l.name) && !info.reparsed)
                .map(|l| format!("{qe}{}{qe} as {qe}{}{qe}", l.written, l.guarded))
                .collect::<Vec<_>>()
                .join(" and ");
            let bt = format!("bind {}", ze.iter().map(|l| format!("${l}")).collect::<Vec<_>>().join(" or ")) + &if kt.is_empty() { String::new() } else { format!(" and rewrite its {kt}") };
            return if ve {
                format!("{bt} (in an inline `sh -c` script, single-quote the script so this shell does not expand the positional) or use a literal absolute path")
            } else {
                format!("{bt} or use a literal path")
            };
        }
        if info.reparsed {
            return if ve {
                format!("use a literal absolute path: this {command} is parsed again before it runs (it is inside a quoted string or after eval), so a pasted guard's quotes would not protect it")
            } else {
                format!("use a literal path: the {command} is parsed again before it runs")
            };
        }
        let mut st = u.clone();
        for l in &a {
            st = st.replacen(&l.guarded, "", 1);
        }
        if a.is_empty() || st.contains('$') {
            return if ve { "use a literal absolute path: this check cannot verify part of this target".into() } else { "use a literal path: this check cannot verify part of this target".into() };
        }
        if ve {
            format!("rewrite it as {qe}{u}{qe}, which makes the shell stop with an error instead of running {command} when {zs} is unset or empty, or use a literal absolute path")
        } else {
            format!("rewrite it as {u} or use a literal path")
        }
    };
    let ie = if in_sub { " (inside a command substitution)" } else { "" };
    if let Some((value, becomes)) = &info.derived {
        let je = mcn(&pcn(g)).unwrap_or_else(|| z[0].clone());
        let tail_sub = if in_sub { " inside command substitution" } else { "" };
        return av(
            command,
            format!("Dangerous {command} operation detected in `{h}`{ie}. This command sets ${je} from `{value}`, which {becomes}, so this {command} can remove that directory. A `${{{je}:?}}` guard does not help, because ${je} is not empty. This requires explicit approval and cannot be auto-allowed by permission rules.\n\nUse a literal absolute path instead."),
            format!("on possibly-empty variable path{tail_sub}: {g} in `{h}` (use a literal path: ${je} is set in this command from {value}, which {becomes})"),
            "derived_var",
        );
    }
    if let Some(name) = &info.unread_expansion_of {
        let tail_sub = if in_sub { " inside command substitution" } else { "" };
        return av(
            command,
            format!("Dangerous {command} operation detected in `{h}`{ie}. The target '{g}' holds a shell expansion whose value this check can't work out. When ${name} is unset or empty, it may become `/`, `/*`, or a top-level path. This requires explicit approval and cannot be auto-allowed by permission rules."),
            format!("on possibly-empty variable path{tail_sub}: {g} in `{h}`"),
            "variable_path",
        );
    }
    let se = if zvn(command, h) && !info.assigned && re_jvn().is_match(g) && !z.iter().any(|v| ggt(v)) { " (empty variable can remove everything)" } else { "" };
    let tail_sub = if in_sub { " inside command substitution" } else { "" };
    let pe = format!("on possibly-empty variable path{tail_sub}: {g}");
    let ze2 = format!(" in `{h}` ({})", te(false));
    let full = format!("Dangerous rm operation {pe}{se}{ze2}");
    let kf = full.replace('<', "&lt;").replace('>', "&gt;");
    let short = kf.chars().count() <= MGT;
    let message = format!("Dangerous {command} operation detected in `{h}`{ie}. The target '{g}' is a shell variable expansion: when {zs} is unset or empty it ")
        + &(if info.root_child.is_none() { "becomes `/`, `/*` or a top-level path. ".to_string() } else { format!("becomes `/{}`. ", info.root_child.as_deref().unwrap_or("")) })
        + "This requires explicit approval and cannot be auto-allowed by permission rules.\n\n"
        + &(if info.root_child.is_none() {
            format!("This check does not fire on a target that cannot expand to the filesystem root: {}.", te(true))
        } else {
            format!("This check does not fire on a target that cannot expand to a top-level directory: {}.", te(true))
        });
    let tail = if short { format!("{pe}{se}{ze2}") } else { format!("{pe}{ze2}") };
    let rule = if info.root_child.is_some() {
        "var_root_child"
    } else if info.assigned {
        "variable_path_set_in_command"
    } else {
        "variable_path"
    };
    av(command, message, tail, rule)
}

fn zvn(command: &str, invocation: &str) -> bool {
    lre!(re_q, r#""[^"]*"|'[^']*'"#, "");
    lre!(re_r, r"\s(?:--r|-[a-zA-Z]*[rR])", "");
    let s = re_q().replace_all(invocation, "\"\"");
    let head = s.split(" -- ").next().unwrap_or("");
    command == "rm" && re_r().is_match(head)
}

fn pcn(e: &str) -> String {
    let b: Vec<char> = e.chars().collect();
    let mut o = b.len();
    while o > 0 && matches!(b[o - 1], '\u{e020}' | '"' | '\'') {
        o -= 1;
    }
    let mut s = o;
    while s > 0 && matches!(b[s - 1], '/' | '*' | '.') {
        s -= 1;
    }
    if s < o && b[s] == '/' {
        b[..s].iter().collect()
    } else {
        e.to_string()
    }
}

fn mcn(e: &str) -> Option<String> {
    lre!(re_m, r#"^[\uE020"']*\$(?:\{([A-Za-z_][A-Za-z0-9_]*)(?::?[?-][^}]*)?\}|([A-Za-z_][A-Za-z0-9_]*))[\uE020"']*$"#, "");
    let c = re_m().captures(e)?;
    c.get(1).or_else(|| c.get(2)).map(|m| m.as_str().to_string())
}

#[derive(Clone, Debug, Default)]
pub struct Hit {
    pub command: String,
    pub target: String,
    pub invocation: String,
    pub reparsed: bool,
    pub root_child: Option<String>,
    pub unread_expansion_of: Option<String>,
    pub assigned: bool,
    pub derived: Option<(String, String)>,
}

lre!(re_wbr, &format!(r"^(?:__TRACKED_VAR__)+[\\/]+({DCN})(?:[\\/]+\*+)*[\\/]*$"), "i");
lre!(re_ybr, r"^\/(?:system\/)?volumes(?:\/[^/]+){0,2}$|^\/mnt\/(?:[^/]+|[a-z]\/[^/]+)$|^\/(?:run\/)?media(?:\/[^/]+){0,3}$", "i");

pub fn critical_path(e: &str, home: &str) -> bool {
    super::jsre::checked(|| critical_as_written(e, home) || git_bash_drive(e).is_some_and(|drive| critical_as_written(&drive, home))).unwrap_or(true)
}

pub fn git_bash_drive(e: &str) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    lre!(re_device, r"^[\\/]{2}(?:[?.][\\/]([A-Za-z]):|(?:localhost|127\.0\.0\.1)[\\/]([A-Za-z])\$)(?=$|[\\/])", "i");
    if let Some(c) = re_device().captures(e) {
        let letter = c.get(1).or_else(|| c.get(2)).map(|m| m.as_str()).unwrap_or_default();
        let rest = &e[c.get(0).map(|m| m.end()).unwrap_or_default()..];
        return Some(format!("{letter}:{}", if rest.is_empty() { "\\" } else { rest }));
    }
    lre!(re_sbr, r"^[\\/](?:(?:proc[\\/])?cygdrive[\\/])?([A-Za-z])(?:[\\/]|$)", "i");
    let c = re_sbr().captures(e)?;
    let letter = c.get(1)?;
    let rest = e[letter.end()..].replace('/', "\\");
    Some(format!("{}:{}", letter.as_str().to_uppercase(), if rest.is_empty() { "\\".to_string() } else { rest }))
}

fn windows_unplaceable(e: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let o = e.replace('\\', "/");
    let bytes = o.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if drive && bytes.get(2).is_some_and(|byte| *byte != b'/') {
        return true;
    }
    let s = if drive && bytes.get(2) == Some(&b'/') { &o[2..] } else { o.as_str() };
    let unc = o.starts_with("//") && o.as_bytes().get(2).is_some_and(|byte| *byte != b'/');
    s.starts_with('/') && !unc && posix_normalize(s) != s
}

fn posix_normalize(s: &str) -> String {
    let normalized = perm::normalize(s);
    if s.ends_with('/') && normalized != "/" { format!("{normalized}/") } else { normalized }
}

fn critical_as_written(e: &str, home: &str) -> bool {
    let mut cands = vec![e.to_string()];
    let compact: String = {
        let mut parts: Vec<&str> = Vec::new();
        for (i, s) in e.split('/').enumerate() {
            if s != "." || i == 0 {
                parts.push(s);
            }
        }
        let j = parts.join("/");
        if j.is_empty() && e.starts_with('/') { "/".to_string() } else { j }
    };
    if !cands.contains(&compact) {
        cands.push(compact);
    }
    cands.iter().any(|n| {
        let t = lre_slashes(n);
        te_critical(&t, home)
    })
}

fn lre_slashes(e: &str) -> String {
    lre!(re_s, r"[\\/]+", "");
    re_s().replace_all(e, "/")
}

fn mac_private(d: &str) -> String {
    lre!(re_p, r"^\/private\/(etc|var|tmp|home)(\/|$)", "i");
    if cfg!(target_os = "macos") {
        re_p().replace_with(d, |c| format!("/{}{}", c.get(1).map(|m| m.as_str()).unwrap_or(""), c.get(2).map(|m| m.as_str()).unwrap_or("")))
    } else {
        d.to_string()
    }
}

fn te_critical(e: &str, home: &str) -> bool {
    if e == "*" || e.ends_with("/*") {
        return true;
    }
    let t = mac_private(e);
    let i = if t == "/" { t.clone() } else { t.trim_end_matches('/').to_string() };
    let i = if i.is_empty() { "/".to_string() } else { i };
    if i == "/" {
        return true;
    }
    lre!(re_drive, r"^[A-Za-z]:\/?$", "");
    if re_drive().is_match(&i) {
        return true;
    }
    let o = mac_private(&lre_slashes(home)).trim_end_matches('/').to_string();
    let eq = |a: &str, b: &str| if cfg!(any(target_os = "macos", windows)) { a.to_lowercase() == b.to_lowercase() } else { a == b };
    if eq(&i, &o) {
        return true;
    }
    let (rhome, _) = perm::realpath(home);
    let u = lre_slashes(&rhome).trim_end_matches('/').to_string();
    for d in [&o, &u] {
        if d != &o && eq(&i, d) {
            return true;
        }
    }
    if perm::dirname(&i) == "/" {
        return true;
    }
    lre!(re_drive_child, r"^[A-Za-z]:\/[^/]+$", "");
    re_drive_child().is_match(&i)
}

fn mounted_drive(bt: &str) -> bool {
    lre!(re_t, r"(.)\/$", "");
    let l = re_t().replace_all(&perm::normalize(bt), "$1");
    bt.starts_with('/') && re_ybr().is_match(&l)
}

fn jvn(e: &str) -> String {
    lre!(re_t, r"(.)\/$", "");
    re_t().replace_all(&perm::normalize(&e.replace('\\', "/")), "$1")
}

fn abr(e: &str) -> String {
    perm::normalize(e)
}

fn replace_glob_tail(tt: &str) -> String {
    lre!(re_g, r"[\\/]\*+(?:[\\/]\*+)*[\\/]*$", "");
    let r = re_g().replace_all(tt, "");
    if r.is_empty() { "/".to_string() } else { r }
}

lre!(re_rm_flag, r"^--r|^-[a-zA-Z]*[rR]", "");
lre!(re_flag_marker, r"^(?:-|__(?:CMDSUB(?:_OUTPUT)?|TRACKED_VAR)__)", "");

pub fn j_dollar(env: &Env, command: &str, o: &[String], cd_h: bool, cd_y: bool) -> Perm {
    let s = env.cwd.as_str();
    let operands: Vec<String> = super::paths::path_args(command, o, &env.home);
    let (a_real, _) = perm::realpath(s);
    let u: Vec<String> = if a_real == s { vec![s.to_string()] } else { vec![s.to_string(), a_real.clone()] };
    let mut z: Vec<String> = Vec::new();
    for pe in u.iter().cloned().chain(env.roots.iter().cloned()) {
        let (ze, _) = perm::realpath(&pe);
        for x in if ze == pe { vec![pe.clone()] } else { vec![pe.clone(), ze] } {
            if !z.contains(&x) {
                z.push(x);
            }
        }
    }
    let upto: &[String] = match o.iter().position(|x| x == "--") {
        Some(i) => &o[..i],
        None => o,
    };
    let e_rec = upto.iter().any(|pe| re_rm_flag().is_match(pe) || (!pe.contains('/') && (pe.contains("__CMDSUB__") || has_placeholder(pe)) && re_flag_marker().is_match(pe)));
    let mut le: Option<Perm> = None;
    let mut se: Option<Perm> = None;
    for pe in &operands {
        if let Some(c) = re_wbr().captures(pe) {
            let kt = c.get(1).unwrap().as_str().to_string();
            let bt = display_placeholders(pe);
            return av(
                command,
                format!("Dangerous {command} operation detected: '{bt}'\n\nThe target starts with a shell expansion this check cannot read and ends in a top-level directory name: if the expansion is empty, this removes '/{kt}'. This requires explicit approval and cannot be auto-allowed by permission rules.\n\nUse a literal absolute path instead."),
                format!("on possibly-empty variable path: {bt} (use a literal path: when the expansion is empty this removes /{kt})"),
                "placeholder_root_child",
            );
        }
        {
            lre!(re_bs, r"^\\+$", "");
            if re_bs().is_match(pe) {
                return av(
                    command,
                    format!("Dangerous {command} operation detected: '{pe}'\n\nA backslash-only target is the drive root in Git Bash on Windows. This requires explicit approval and cannot be auto-allowed by permission rules.\n\nWrite the directory you mean as a path, for example /c/work/build or C:/work/build."),
                    format!("on drive root: {pe}"),
                    "backslash_only",
                );
            }
        }
        if windows_unplaceable(pe) {
            let shown = ydisp(pe);
            se.get_or_insert_with(|| {
                av(
                    command,
                    format!("Dangerous {command} operation detected: '{shown}'\n\nGit Bash may read this Windows path differently from this check, so where it lands is unknown. This requires explicit approval and cannot be auto-allowed by permission rules.\n\nWrite the directory you mean as a plain path, for example /c/work/build or C:/work/build."),
                    format!("on a Windows path this check cannot place: {shown}"),
                    "windows_unplaceable_path",
                )
            });
        }
        let ze = perm::tilde(pe, &env.home);
        let ve = if perm::is_absolute(&ze) { ze.clone() } else { perm::resolve(s, &ze) };
        let qe = ydisp(&ve);
        let je = |msg: String, tail: String, rule: &'static str| -> Perm {
            if cd_y && !perm::is_absolute(&ze) {
                brr(command, pe, rule)
            } else {
                av(command, msg, tail, rule)
            }
        };
        let mut tt = ve.clone();
        let mut kt = String::new();
        while kt != tt {
            kt = tt.clone();
            let bt = replace_glob_tail(&tt);
            if bt != tt {
                tt = if bt.contains(['/', '\\']) { abr(&bt) } else { bt };
            }
        }
        let zflag = tt != ve;
        lre!(re_tail_glob, r"[\\/]\*$", "");
        if cd_h && zflag && !perm::is_absolute(&ze) && re_tail_glob().is_match(&ve) {
            return je(
                format!("Dangerous {command} operation detected: '{qe}'\n\nThis command also changes directories, so this relative glob target requires explicit approval and cannot be auto-allowed by permission rules."),
                format!("on statically-unresolvable target: {qe}"),
                "relative_glob_after_cd",
            );
        }
        let mut st = tt.clone();
        if !perm::is_absolute(&ze) {
            let separator = if cfg!(windows) { '\\' } else { '/' };
            let kt2 = if s.ends_with(['/', '\\']) { s.to_string() } else { format!("{s}{separator}") };
            if tt.starts_with(&kt2) {
                st = tt[kt2.len()..].to_string();
            } else if tt == s {
                st = String::new();
            }
        }
        lre!(re_dotdot_seg, r"(^|[\\/])\.\.([\\/]|$)", "");
        lre!(re_star_slash, r"\*[\\/]+$", "");
        lre!(re_glob_ch, r"[*?[]", "");
        let rmdir_p = command == "rmdir" && re_tail_glob().is_match(&ve) && o.iter().any(|k| k.starts_with("--p") || (k.starts_with('-') && !k.starts_with("--") && k[1..].chars().take_while(|c| c.is_ascii_lowercase()).count() > 0 && k.contains('p') && k[1..].chars().all(|c| c.is_ascii_lowercase())));
        if zflag
            && (perm::dotdot_after_segment(&ze)
                || has_placeholder(&ve)
                || ze.starts_with('~')
                || (!perm::is_absolute(&ze) && re_dotdot_seg().is_match(&ze) && re_tail_glob().is_match(&ve))
                || rmdir_p
                || (!perm::is_absolute(&ze) && re_star_slash().is_match(&ze) && re_tail_glob().is_match(&ve)))
        {
            return je(
                format!("Dangerous {command} operation detected: '{qe}'\n\nThis command's removal target cannot be statically resolved to a directory. This requires explicit approval and cannot be auto-allowed by permission rules."),
                format!("on statically-unresolvable target: {qe}"),
                "unresolvable_target",
            );
        }
        if !zflag || !re_glob_ch().is_match(&st) {
            let mut kts = vec![tt.clone()];
            if tt != ve {
                let (bt, _) = perm::realpath(&tt);
                if bt != tt {
                    kts.push(bt);
                }
            }
            for bt in &kts {
                if critical_path(bt, &env.home) {
                    let j = jvn(bt);
                    let rule = if j == "/" {
                        "root"
                    } else if j == jvn(&env.home) {
                        "home"
                    } else if perm::basename(&j) == "tmp" {
                        "tmp"
                    } else {
                        "other_critical_path"
                    };
                    return je(
                        format!("Dangerous {command} operation detected: '{qe}'\n\nThis command would remove a critical system directory. This requires explicit approval and cannot be auto-allowed by permission rules."),
                        format!("on critical path: {qe}"),
                        rule,
                    );
                }
                let lt: &[String] = if zflag { &z } else { &u };
                let holds_workspace = |target: &str| lt.iter().any(|rn| perm::within(rn, target));
                if holds_workspace(bt) || git_bash_drive(bt).is_some_and(|drive| holds_workspace(&drive)) {
                    return je(
                        format!("Dangerous {command} operation detected: '{qe}'\n\nThis command would remove a workspace directory (the working directory, an additional working directory, or one of their parent directories). This requires explicit approval and cannot be auto-allowed by permission rules."),
                        format!("on working directory or its ancestor: {qe}"),
                        "working_directory",
                    );
                }
            }
            if le.is_none() && !env_flag("CLAUDE_CODE_DISABLE_MOUNTED_DRIVE_RM_PROMPT") && command == "rm" && (e_rec || zflag) && kts.iter().any(|bt| mounted_drive(bt)) {
                le = Some(av(
                    command,
                    format!("Dangerous {command} operation detected: '{qe}'\n\nThis command would remove a mounted drive, the folder that holds mounted drives, or a file or folder at the top level of a drive. This requires explicit approval and cannot be auto-allowed by permission rules.\n\nIf you meant something deeper inside, name it by its full path."),
                    format!("on mounted drive path: {qe}"),
                    "mounted_drive_path",
                ));
            }
        }
        if zflag && re_tail_glob().is_match(&ve) {
            let count = |x: &str| x.split(['/', '\\']).filter(|t| !t.is_empty() && *t != ".").count();
            let kt3 = count(&ve) as i64 - count(&tt) as i64;
            let bt3 = st.split(['/', '\\']).filter(|t| re_glob_ch().is_match(t)).count() as i64;
            if kt3 + bt3 > 1 {
                return av(
                    command,
                    format!("Dangerous {command} operation detected: '{qe}'\n\nThis command's glob pattern traverses directories that cannot be statically enumerated. This requires explicit approval and cannot be auto-allowed by permission rules."),
                    format!("on statically-unresolvable target: {qe}"),
                    "multi_level_glob",
                );
            }
        }
    }
    le.or(se).unwrap_or_else(|| Perm::pass(&format!("No dangerous removals detected for {command} command")))
}

fn ydisp(e: &str) -> String {
    display_placeholders(e).replace("__CMDSUB__", "$(\u{2026})")
}

fn brr(command: &str, target: &str, rule: &'static str) -> Perm {
    let g = ydisp(target);
    av(
        command,
        format!("Dangerous {command} operation detected: '{g}'\n\nClaude Code can't follow the directory changes in this command, so it can't tell what that target would remove. This requires explicit approval and cannot be auto-allowed by permission rules."),
        format!("on '{g}': Claude Code can't follow the directory changes in this command, so it can't tell what that would remove"),
        rule,
    )
}

pub fn oq(e: &str, o: bool) -> String {
    let b = bytes(e);
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut g: Option<u8> = None;
    let mut h = false;
    let mut y = 0;
    while y < b.len() {
        let r = b[y];
        if h {
            if r == b'\n' {
                h = false;
                out.push(r);
            } else {
                out.push(b' ');
            }
            y += 1;
            continue;
        }
        if g.is_none() {
            if r == b'\\' {
                out.push(r);
                if let Some(n) = b.get(y + 1) {
                    out.push(*n);
                }
                y += 2;
                continue;
            }
            if r == b'#' && (y == 0 || matches!(b[y - 1], b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|' | b'(' | b')')) {
                h = true;
                out.push(b' ');
                y += 1;
                continue;
            }
            if r == b'"' || r == b'\'' {
                g = Some(r);
            }
            out.push(r);
            y += 1;
            continue;
        }
        if r == b'\\' && fj(b, y, g) {
            if o {
                out.push(b' ');
                out.push(b' ');
            } else {
                out.push(r);
                if let Some(n) = b.get(y + 1) {
                    out.push(*n);
                }
            }
            y += 2;
            continue;
        }
        if Some(r) == g {
            g = None;
            out.push(r);
            y += 1;
            continue;
        }
        if o {
            out.push(b' ');
        } else {
            out.push(r);
        }
        y += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn fcn(e: &str, o: usize) -> usize {
    let b = bytes(e);
    let s = |g: bool| -> Option<usize> {
        let mut h = o;
        let mut y: i32 = 0;
        let mut r: Option<u8> = None;
        while h < b.len() {
            let a = b[h];
            if a == b'\\' && (r == Some(b'`') || fj(b, h, r)) {
                h += 2;
                continue;
            }
            if let Some(q) = r {
                if a == q {
                    r = None;
                }
                h += 1;
                continue;
            }
            if y == 0 && (a == b'"' || a == b'\'' || a == b'`') {
                r = Some(a);
            } else if g && (a == b'(' || (a == b'{' && h >= 1 && b[h - 1] == b'$' && (h < 2 || (b[h - 2] != b'$' && b[h - 2] != b'\\')))) {
                y += 1;
            } else if g && (a == b')' || a == b'}') && y > 0 {
                y -= 1;
            } else if y == 0 && matches!(a, b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|') {
                break;
            }
            h += 1;
        }
        (y == 0 && r.is_none()).then_some(h)
    };
    s(true).or_else(|| s(false)).unwrap_or(b.len())
}

struct Prefix {
    end: usize,
    prefix: bool,
    conditional: bool,
}

fn xbr(e: &str, o: usize) -> (usize, bool) {
    lre!(re_a, r"^[A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?\+?=", "");
    let b = bytes(e);
    let mut s = o;
    loop {
        while s < b.len() && (b[s] == b' ' || b[s] == b'\t') {
            s += 1;
        }
        if s >= b.len() || matches!(b[s], b';' | b'\n' | b')' | b'#') {
            return (s, false);
        }
        if b[s] == b'&' || b[s] == b'|' {
            return (s, b.get(s + 1) != Some(&b[s]));
        }
        let m = re_a().captures(sub(e, s, (s + 1024).min(e.len())));
        match m {
            None => return (s, true),
            Some(c) => s = fcn(e, s + c.get(0).unwrap().end()),
        }
    }
}

lre!(re_rbr, r"(?:^|[;&|({\n]|\b(?:then|do|else|elif)\b|!)[ \t]*unset[ \t]+(?:-[a-z][ \t]+)*((?:[A-Za-z_][A-Za-z0-9_]*[ \t]*)+)", "");
lre!(re_vbr, r"(?:^|[;&|({]|\n|\b(?:then|do|else|elif)\b)\s*for\s+([A-Za-z_][A-Za-z0-9_]*)\s+in\s+([^;\n]*)", "");
lre!(re_wfe, r"(?:^|[\s;&|(])([A-Za-z_][A-Za-z0-9_]*)=", "");
lre!(re_rm_word, r"\brm(?:dir)?\b", "i");
lre!(re_trap, r"(?:^|[\s;&|({])trap\s+(?:--\s+)?\$?'[^']*\brm\b", "");

fn dgt(e: &str, home: &str) -> bool {
    lre!(re_q, r#"^(["'])([\s\S]*)\1$"#, "");
    lre!(re_t, r"((?!\/).|(?<!.)\/)\/+$", "");
    let o0 = match re_q().captures(e) {
        Some(c) => c.get(2).unwrap().as_str().to_string(),
        None => e.to_string(),
    };
    let o = re_t().replace_all(&o0, "$1");
    lre!(re_default, r"^\$\{[A-Za-z_][A-Za-z0-9_]*:?-([^}$`]*)\}$", "");
    let s = re_default().captures(&o).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
    lre!(re_slashes, r"^\/+$", "");
    lre!(re_dots, r"(?:^|\/)\.\.?\/*$", "");
    lre!(re_home, r"^\$\{?HOME\}?$", "");
    re_slashes().is_match(&o)
        || re_dots().is_match(&o)
        || re_home().is_match(&o)
        || (!o.contains(['$', '`']) && critical_path(&perm::tilde(&o, home), home))
        || s.is_some_and(|s| !s.is_empty() && critical_path(&perm::tilde(&s, home), home))
}

fn cbr(e: &str) -> String {
    lre!(re_open, r"(?:^|[^<$(])<<(?!<)", "");
    lre!(re_head, r#"^<<-?\s*\\?["']?([A-Za-z_][A-Za-z0-9_]*)(?![A-Za-z0-9_])["']?[^\n]*\n"#, "");
    let mut o = e.to_string();
    let mut s = oq(&o, true);
    let mut pos = 0;
    loop {
        let Some((ms, me)) = re_open().find_from(&s, pos) else { break };
        let y = me - 2;
        let _ = ms;
        let rest = sub(&o, y, o.len()).to_string();
        let Some(rc) = re_head().captures(&rest) else {
            pos = me;
            continue;
        };
        let a = y + rc.get(0).unwrap().end();
        let delim = rc.get(1).unwrap().as_str().to_string();
        let end_re = uncached(&format!(r"^\t*{delim}[ \t]*$"), "m");
        let after = sub(&o, a, o.len()).to_string();
        let z = match end_re.find_from(&after, 0) {
            Some((_, ze)) => a + ze,
            None => o.len(),
        };
        lre!(re_nonnl, r"[^\n]+", "");
        let body = sub(&o, a, z).to_string();
        let blanked = re_nonnl().replace_with(&body, |c| " ".repeat(c.get(0).unwrap().as_str().len()));
        o = format!("{}{}{}", sub(&o, 0, a), blanked, sub(&o, z, o.len()));
        s = oq(&o, true);
        pos = z;
    }
    o
}

fn abr_join(e: &str) -> String {
    if !e.contains("\\\n") {
        return e.to_string();
    }
    let o = oq(e, true);
    let ob = bytes(&o);
    let eb = bytes(e);
    let mut s: Vec<u8> = eb.to_vec();
    let mut g = ob.len().saturating_sub(1);
    while g > 0 {
        if ob[g] == b'\n' && ob[g - 1] == b'\\' && !(g >= 2 && ob[g - 2] == b'\\' && eb[g - 1] == b'\\') {
            s.drain(g - 1..=g);
        }
        g -= 1;
    }
    String::from_utf8_lossy(&s).into_owned()
}

#[derive(Clone, Debug, Default)]
pub struct Assignments {
    pub set: HashSet<String>,
    pub emptied: HashSet<String>,
    pub root_valued: HashSet<String>,
    pub derived: HashMap<String, (String, String)>,
}

struct Ev {
    index: usize,
    names: Vec<String>,
    bound: Option<bool>,
    rootish: bool,
    until: i64,
}

fn lcn(e: &str) -> bool {
    e == "HOME" || e == "PWD"
}

lre!(re_tbr, r"^\s*(?:(cd|pwd|dirname)(?![A-Za-z0-9_-])|git\s+(rev-parse)\b)", "");
lre!(re_obr_arg, r"^\s*(?:cd|dirname)\s+(?:--?\w*\s+)*([^\s;&|]*)", "");

fn obr(e: &str) -> bool {
    let o: Vec<&str> = e.split("&&").collect();
    o[0].trim().is_empty() && o[1..].iter().all(|s| !s.contains([';', '|', '&']))
}

fn mbr(e: &str) -> Option<String> {
    lre!(re_q, r#"^"([\s\S]*)"$"#, "");
    lre!(re_sl, r"\/+$", "");
    let o1 = match re_q().captures(e) {
        Some(c) => c.get(1).unwrap().as_str().to_string(),
        None => e.to_string(),
    };
    let o = re_sl().replace_all(&o1, "");
    lre!(re_bt, r"^`([^`]*)`$", "");
    if let Some(c) = re_bt().captures(&o) {
        return Some(c.get(1).unwrap().as_str().to_string());
    }
    if !o.starts_with("$(") {
        return None;
    }
    let b = bytes(&o);
    let mut g = 0i32;
    let mut h: Option<u8> = None;
    let mut y = 1;
    while y < b.len() {
        let r = b[y];
        if r == b'\\' && fj(b, y, h) {
            y += 1;
        } else if h.is_some() {
            if Some(r) == h {
                h = None;
            }
        } else if r == b'"' || r == b'\'' {
            h = Some(r);
        } else if r == b'(' {
            g += 1;
        } else if r == b')' {
            g -= 1;
            if g == 0 {
                return if y == b.len() - 1 { Some(sub(&o, 2, y).to_string()) } else { None };
            }
        }
        y += 1;
    }
    None
}

fn uqn(e: &str, o: &dyn Fn(&str) -> bool) -> Option<String> {
    lre!(re_b, &format!(r#"^[\uE020"']*\$(?:\{{([A-Za-z_][A-Za-z0-9_]*)(?::?-(?:["']{{2}}|"?\$\{{?([A-Za-z_][A-Za-z0-9_]*)\}}?"?)?)?\}}|([A-Za-z_][A-Za-z0-9_]*))[\uE020"']*\\?\/({DCN})(?:[\\/]+\*+)*\/?[\uE020"']*$"#), "i");
    lre!(re_dots, r"\/(?:\.\/)+", "");
    lre!(re_slashes, r"\/{2,}", "");
    let t = re_slashes().replace_all(&re_dots().replace_all(e, "/"), "/");
    let c = re_b().captures(&t)?;
    let g = c.get(1).or_else(|| c.get(3))?.as_str().to_string();
    let h = c.get(2).map(|m| m.as_str().to_string());
    if o(&g) && h.as_ref().is_none_or(|h| o(h)) {
        Some(c.get(4).unwrap().as_str().to_string())
    } else {
        None
    }
}

lre!(re_acn, r#"^[\uE020"']*\$(?:\{[A-Za-z_][A-Za-z0-9_]*(?::?-(?:["']{2}|"?\$\{?[A-Za-z_][A-Za-z0-9_]*\}?"?)?)?\}|[A-Za-z_][A-Za-z0-9_]*)[\uE020"']*\\?\/(?:[*?[{]|\$|\/|["']|\uE020|$)"#, "");

pub fn bgt(e: &str, home: &str, may_be_unset: &dyn Fn(&str) -> bool) -> Assignments {
    lre!(re_pua, r"[\uE000-\uF8FF]", "");
    let trimmed: String = if e.len() > HGT { sub(e, 0, HGT).to_string() } else { e.to_string() };
    let s = abr_join(&cbr(&re_pua().replace_all(&trimmed, "")));
    let g = oq(&s, true);
    let h = oq(&s, false);
    let y: i64 = if re_trap().is_match(&h) {
        s.len() as i64
    } else {
        re_rm_word().find_all(&h).iter().map(|(a, _)| *a as i64).max().unwrap_or(-1)
    };
    let mut r: HashSet<String> = HashSet::new();
    let mut a: HashSet<String> = HashSet::new();
    let mut u: HashSet<String> = HashSet::new();
    let mut z: HashSet<String> = HashSet::new();
    let mut zmap: HashMap<String, (String, String)> = HashMap::new();
    let mut events: Vec<Ev> = Vec::new();
    for m in re_rbr().captures_all(&g) {
        let (ms, _) = m[0].unwrap();
        let (n0, n1) = m[1].unwrap();
        events.push(Ev { index: ms, names: sub(&g, n0, n1).trim().split_whitespace().map(str::to_string).collect(), bound: Some(false), rootish: false, until: -1 });
        events.last_mut().unwrap().bound = None;
        events.last_mut().unwrap().until = -2;
    }
    for m in re_vbr().captures_all(&g) {
        let (ms, me) = m[0].unwrap();
        // `\n(?<!\n[^\S\n]*\n)`: a newline that does not follow a blank line.
        if g.as_bytes().get(ms) == Some(&b'\n') {
            let before = &g[..ms];
            if let Some(p) = before.rfind('\n') {
                if before[p + 1..].chars().all(|c| c.is_whitespace() && c != '\n') {
                    continue;
                }
            }
        }
        let (n0, n1) = m[1].unwrap();
        let (w0, w1) = m[2].unwrap();
        let _ = (w0, w1);
        let ze = me;
        let list_len = w1 - w0;
        let st = sub(&s, ze - list_len, ze).trim().to_string();
        lre!(re_empty, r#"""|''"#, "");
        lre!(re_dq, r#"(?:^|\s)"[^"$`]*[$`][^"]*"(?=\s|$)"#, "");
        let kt = !st.is_empty() && !re_empty().is_match(&st) && !re_dq().is_match(&st);
        let bt = if st.contains(['$', '`']) {
            lre!(re_done, r"\bdone\b", "");
            re_done().find_from(sub(&g, ze, g.len()), 0).map(|(a, _)| a)
        } else {
            None
        };
        events.push(Ev {
            index: ms,
            names: vec![sub(&s, n0, n1).to_string()],
            bound: if kt { Some(true) } else { None },
            rootish: kt && !st.contains(char::is_whitespace) && dgt(&st, home),
            until: bt.map(|b| (ze + b) as i64).unwrap_or(-1),
        });
        let last = events.last_mut().unwrap();
        if !kt {
            last.bound = None;
        }
        last.until = if last.until >= 0 { last.until } else { -1 };
        // distinguish for-loops (until may be -1) from unsets (until -2): keep `kind` implicit by sign
    }
    let mut evs: Vec<(usize, Vec<String>, Option<bool>, bool, bool)> = Vec::new();
    for ev in &events {
        let is_unset = ev.until == -2;
        evs.push((ev.index, ev.names.clone(), if is_unset { Some(false) } else { ev.bound }, ev.rootish, is_unset));
        if ev.until >= 0 {
            evs.push((ev.until as usize, ev.names.clone(), None, false, false));
        }
    }
    evs.retain(|e| (e.0 as i64) < y);
    evs.sort_by_key(|e| e.0);
    let mut evs: std::collections::VecDeque<_> = evs.into();
    let mut le = |tt: usize, r: &mut HashSet<String>, a: &mut HashSet<String>, u: &mut HashSet<String>, z: &mut HashSet<String>, zmap: &mut HashMap<String, (String, String)>| {
        while evs.front().is_some_and(|e| e.0 < tt) {
            let (_, names, bound, rootish, _) = evs.pop_front().unwrap();
            for bt in names {
                r.remove(&bt);
                a.remove(&bt);
                u.remove(&bt);
                z.remove(&bt);
                zmap.remove(&bt);
                match bound {
                    Some(true) => {
                        r.insert(bt.clone());
                        if rootish {
                            z.insert(bt.clone());
                        }
                    }
                    Some(false) => {
                        a.insert(bt.clone());
                    }
                    None => {}
                }
            }
        }
    };
    let mut se: usize = 0;
    let mut pe: Option<Prefix> = None;
    let mut ze: usize = 0;
    let mut ve = false;
    let mut qe: usize = 0;
    let mut je: usize = 0;
    let gb = bytes(&g);
    let mut pos = 0usize;
    loop {
        let Some(caps) = re_wfe().captures_from(&g, pos) else { break };
        let m0 = caps.get(0).unwrap();
        if (m0.start() as i64) >= y {
            break;
        }
        let ze_name = caps.get(1).unwrap().as_str().to_string();
        let st = m0.end();
        let kt = fcn(&s, st);
        pos = kt.max(st);
        if pos <= m0.start() {
            pos = m0.start() + 1;
        }
        let bt = st - ze_name.len() - 1;
        while je < bt {
            let ko = gb[je];
            if ko == b'\n' && ve && sub(&g, ze, je).trim().is_empty() {
                qe = je + 1;
                je += 1;
                continue;
            }
            if matches!(ko, b';' | b'&' | b'|' | b'(' | b'\n') {
                ze = je + 1;
                ve = ko == b'|' && je >= 1 && gb[je - 1] == b'|';
            }
            je += 1;
        }
        let lt = se.max(ze).max(qe);
        let jt_prefix = pe.as_ref().filter(|p| bt < p.end).map(|p| (p.end, p.prefix, p.conditional));
        let rn = match jt_prefix {
            Some((_, _, c)) => c,
            None => ze >= se && ve,
        };
        lre!(re_lead, r"^[\s)]*(?:(?:do|then|else|elif|if|while|until|time|!|\{)\s+)*(?:(?:export|local|declare|typeset|readonly)(?:\s+-\w+)*\s+)?$", "");
        if !re_lead().is_match(sub(&s, lt, bt)) {
            continue;
        }
        se = kt;
        let xt = match jt_prefix {
            Some((end, prefix, conditional)) => Prefix { end, prefix, conditional },
            None => {
                let (end, prefix) = xbr(&g, kt);
                Prefix { end, prefix, conditional: rn }
            }
        };
        let is_prefix = xt.prefix;
        pe = Some(xt);
        if is_prefix {
            continue;
        }
        le(bt, &mut r, &mut a, &mut u, &mut z, &mut zmap);
        let en = sub(&s, st, kt).to_string();
        let hn = mbr(&en);
        let mut un: Option<String> = None;
        if let Some(hn) = &hn {
            let ko = re_tbr().captures(hn);
            if let Some(ko) = ko {
                if ko.get(2).is_some() {
                    un = Some("prints a git value such as the repository root".into());
                } else if ko.get(1).map(|m| m.as_str()) == Some("pwd") {
                    un = Some("prints the current directory".into());
                } else if matches!(ko.get(1).map(|m| m.as_str()), Some("dirname" | "cd")) {
                    let which = ko.get(1).unwrap().as_str().to_string();
                    let oo = re_obr_arg().captures(hn);
                    let yo = oo.as_ref().and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
                    let zn = |co: &str| -> String {
                        lre!(re_tail, r"(?<!\/)\/+(?:[^/]+\/*)?$", "");
                        let r = re_tail().replace_all(co, "");
                        if r.is_empty() {
                            if co.starts_with('/') { "/".to_string() } else { ".".to_string() }
                        } else {
                            r
                        }
                    };
                    let strip_q = |x: &str| -> String {
                        lre!(re_q, r#"^(["'])(.*)\1$"#, "");
                        match re_q().captures(x) {
                            Some(c) => c.get(2).unwrap().as_str().to_string(),
                            None => x.to_string(),
                        }
                    };
                    let simple = oo.is_some()
                        && yo.as_ref().is_some_and(|yo| !yo.is_empty() && !yo.contains(['$', '`']) && !(yo == "\"\"" || yo == "''"))
                        && (if which == "dirname" {
                            !critical_path(&perm::tilde(&zn(&strip_q(yo.as_deref().unwrap())), home), home)
                        } else {
                            obr(sub(hn, oo.as_ref().unwrap().get(0).unwrap().end(), hn.len()))
                        });
                    if !simple {
                        un = Some(if which == "dirname" {
                            if yo.as_ref().is_some_and(|yo| !yo.is_empty() && !yo.contains(['$', '`'])) {
                                format!("prints {}", zn(&strip_q(yo.as_deref().unwrap())))
                            } else {
                                "prints the current directory (as `.`) when its input is empty".to_string()
                            }
                        } else {
                            "prints the current directory when its input is empty (`cd \"\"` stays put)".to_string()
                        });
                    }
                }
            }
        } else if !en.contains(['$', '`']) || {
            lre!(re_v, r#"^"?\$\{?[A-Za-z_]"#, "");
            re_v().is_match(&en)
        } {
            let te = |n: &str| a.contains(n) || u.contains(n) || (!r.contains(n) && !lcn(n) && may_be_unset(n));
            if let Some(ko) = uqn(&en, &te) {
                un = Some(format!("is /{ko} when the variable in it is empty"));
            } else if re_acn().is_match(&en) {
                un = Some("is the filesystem root when the variable in it is empty".into());
            }
        }
        lre!(re_ut, r#"^"?\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?"?\/*$"#, "");
        let ut = re_ut().captures(&en).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
        let n_derived: Option<(String, String)> = match ut.as_deref() {
            Some("PWD") => Some((en.clone(), "is the current directory".into())),
            Some(n) => zmap.get(n).cloned(),
            None => None,
        };
        if let Some(un) = un {
            zmap.insert(ze_name.clone(), (en.clone(), un));
        } else if let Some(nd) = n_derived {
            zmap.insert(ze_name.clone(), nd);
        } else if !rn {
            zmap.remove(&ze_name);
        }
        lre!(re_cn, r#"^"?\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?"?(?:\/[^\s"'$`]*)?"?$"#, "");
        let cn = re_cn().captures(&en).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
        let clean = en.replace(['"', '\''], "");
        lre!(re_dd, r"(?:^|\/)\.\.(?:\/|$)", "");
        let en2 = re_dd().is_match(&clean);
        lre!(re_mn, r#"^(?:""|''|\(\s*\))?$"#, "");
        let mn = re_mn().is_match(&en);
        lre!(re_gn, r#"\/([^\s/$`"')}]+)"?$"#, "");
        let gn = re_gn().captures(&en).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
        lre!(re_xo, r#"^"?\$\{[A-Za-z_][A-Za-z0-9_]*:?-([^\s}$`]+)\}"?$"#, "");
        let xo = re_xo().captures(&en).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
        lre!(re_fo, r"^(?:|\/+|(?:[^/]*\/)*\.\.?\/*)$", "");
        lre!(re_fo_q, r#"^(["'])([\s\S]*)\1$"#, "");
        let fo = match &xo {
            None => true,
            Some(x) => {
                let inner = match re_fo_q().captures(x) {
                    Some(c) => c.get(2).unwrap().as_str().to_string(),
                    None => x.clone(),
                };
                re_fo().is_match(&inner)
            }
        };
        lre!(re_meta, r"^[.?*[\]{}]+$", "");
        let te2 = |n: &str| a.contains(n) || u.contains(n) || (!r.contains(n) && !lcn(n) && may_be_unset(n));
        let co = (!en2 && gn.as_ref().is_some_and(|g| !re_meta().is_match(g)))
            || !fo
            || (if cn.is_some() && !en2 { !te2(cn.as_deref().unwrap()) } else { !mn && !en.contains(['$', '`']) });
        let bo = r.contains(&ze_name);
        let yo2 = z.contains(&ze_name);
        r.remove(&ze_name);
        a.remove(&ze_name);
        u.remove(&ze_name);
        z.remove(&ze_name);
        if co && rn {
            if bo {
                r.insert(ze_name.clone());
                if yo2 || dgt(&en, home) {
                    z.insert(ze_name.clone());
                }
            } else {
                u.insert(ze_name.clone());
            }
        } else if co {
            r.insert(ze_name.clone());
            if dgt(&en, home) || cn.as_ref().is_some_and(|c| z.contains(c)) {
                z.insert(ze_name.clone());
            }
        } else if mn {
            a.insert(ze_name.clone());
        } else {
            u.insert(ze_name.clone());
        }
    }
    le(usize::MAX, &mut r, &mut a, &mut u, &mut z, &mut zmap);
    let emptied: HashSet<String> = a.union(&u).cloned().collect();
    Assignments { set: r, emptied, root_valued: z, derived: zmap }
}

const ZFE: char = '\u{e020}';
const QPE: u32 = 57345;
const L0E: &str = ";|&\n\r()` \t";

fn d9e(n: &str) -> bool {
    matches!(n, "bash" | "sh" | "zsh" | "dash" | "ksh" | "mksh" | "ash" | "hush" | "rbash")
}

fn bfe(w: &str) -> bool {
    matches!(w, "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "!" | "{" | "coproc")
}

fn jfe(w: &str) -> bool {
    matches!(w, "sudo" | "doas" | "exec" | "command" | "env" | "nice" | "nohup" | "busybox" | "time" | "timeout" | "stdbuf" | "setsid" | "ionice" | "pkexec" | "runuser" | "eval" | "xargs")
}

lre!(re_gfe, r"[<>].*$", "s");

fn gfe(e: &str) -> Option<&'static str> {
    lre!(re_a, r"^\\", "");
    lre!(re_b, r"^[^\s=]*\/", "");
    let o = re_gfe().replace_all(e, "");
    let o = re_a().replace_all(&o, "");
    let o = re_b().replace_all(&o, "").to_lowercase();
    match o.as_str() {
        "rm" => Some("rm"),
        "rmdir" => Some("rmdir"),
        _ => None,
    }
}

struct Wv {
    command: &'static str,
    word: String,
    tokens: Vec<String>,
    reparsed: bool,
}

lre!(re_assign_word, r"^[A-Za-z_][A-Za-z0-9_]*\+?=", "");
lre!(re_redir_word, r"^[\d&]*[<>]", "");
lre!(re_redir_only, r"^(?:[0-9]+|&)?(?:>>?[|&]?|<<?<?|<>)$", "");
lre!(re_dollar_start, r"^[$\uE020]", "");

fn wvn(e: &str, o: bool) -> Option<Wv> {
    let s: Vec<&str> = e.split_whitespace().collect();
    let mut g = 0;
    while g < s.len() {
        let z = s[g];
        if gfe(z).is_some() {
            break;
        }
        if bfe(&z.to_lowercase()) || re_assign_word().is_match(z) || re_dollar_start().is_match(z) {
            g += 1;
        } else if re_redir_word().is_match(z) {
            g += 1;
            if re_redir_only().is_match(z) {
                g += 1;
            }
        } else {
            break;
        }
    }
    lre!(re_a, r"^\\", "");
    lre!(re_b, r"^[^\s=]*\/", "");
    lre!(re_quote, r#"^\$?['"]"#, "");
    let h = |z: &str| re_b().replace_all(&re_a().replace_all(z, ""), "").to_lowercase();
    let mut y = false;
    let r = |z: &str, y: bool| -> String { if o && y { re_quote().replace_all(z, "") } else { z.to_string() } };
    let a = |z: &str, y: bool| -> bool {
        let zz = h(&r(z, y));
        jfe(&zz) || (o && zz == "trap")
    };
    while g < s.len() && a(s[g], y) {
        let z = h(&r(s[g], y));
        y = y || z == "eval" || z == "trap";
        g += 1;
        while g < s.len() {
            let zz = r(s[g], y);
            if gfe(&zz).is_some() || a(&zz, y) {
                break;
            }
            if re_redir_word().is_match(&zz) {
                g += 1;
                if re_redir_only().is_match(&zz) {
                    g += 1;
                }
                continue;
            }
            if zz.starts_with('-') {
                g += 1;
                if let Some(next) = s.get(g) {
                    let te = r(next, y);
                    if !te.starts_with('-') && !te.contains('=') && gfe(&te).is_none() && !a(&te, y) {
                        g += 1;
                    }
                }
                continue;
            }
            if re_assign_word().is_match(&zz) || zz.chars().next().is_some_and(|c| c.is_ascii_digit()) || re_dollar_start().is_match(&zz) {
                g += 1;
                continue;
            }
            break;
        }
    }
    let u = if g < s.len() { gfe(&r(s[g], y)) } else { None }?;
    Some(Wv { command: u, word: s[g].to_string(), tokens: s[g + 1..].iter().map(|t| t.to_string()).collect(), reparsed: y })
}

fn ugt(e: &str) -> String {
    e.chars()
        .map(|c| {
            let n = c as u32;
            if n >= QPE && (n - QPE) < L0E.chars().count() as u32 {
                L0E.chars().nth((n - QPE) as usize).unwrap()
            } else {
                c
            }
        })
        .collect()
}

fn bbr(e: &str) -> String {
    lre!(re_bs, r"\\[ \t]", "");
    if !e.contains('"') && !e.contains('\'') && !re_bs().is_match(e) {
        return e.to_string();
    }
    if jpe(e, e.len()).is_some() {
        return e.to_string();
    }
    let hide = |c: char| -> Option<char> { L0E.chars().position(|x| x == c).and_then(|i| char::from_u32(QPE + i as u32)) };
    let chars: Vec<char> = e.chars().collect();
    let mut o = String::new();
    let mut s: Option<char> = None;
    let mut g = 0;
    let fjc = |g: usize, s: Option<char>| -> bool {
        match s {
            Some('\'') => false,
            None => true,
            Some(_) => matches!(chars.get(g + 1), Some('"' | '\\' | '$' | '`')),
        }
    };
    while g < chars.len() {
        let h = chars[g];
        if h == '\\' && fjc(g, s) {
            let r = chars.get(g + 1).copied().unwrap_or('\0');
            let a = if s.is_none() { L0E.chars().position(|x| x == r) } else { None };
            o.push(h);
            match a {
                Some(i) if r == ' ' || r == '\t' => o.push(char::from_u32(QPE + i as u32).unwrap()),
                _ => {
                    if g + 1 < chars.len() {
                        o.push(r)
                    }
                }
            }
            g += 2;
            continue;
        }
        match s {
            None => {
                if h == '"' || h == '\'' {
                    s = Some(h);
                }
                o.push(h);
            }
            Some(q) => {
                if h == q {
                    s = None;
                    o.push(h);
                } else {
                    o.push(hide(h).unwrap_or(h));
                }
            }
        }
        g += 1;
    }
    o
}

fn qvn(e: &str) -> String {
    ugt(&e.replace(['\'', '"'], ""))
}

fn lgt(e: &[String]) -> String {
    lre!(re_ws, r"[\s\x00-\x1f\x7f-\x9f]+", "");
    re_ws().replace_all(&ugt(&e.join(" ")).replace(ZFE, "$(\u{2026})"), " ")
}

fn gvn(e: &str) -> String {
    lre!(re_t, r"(^|[^\\)]|(?<=\\)\))\)+$", "");
    re_t().replace_all(e, "$1")
}

pub struct St<'a> {
    pub may_be_unset: &'a dyn Fn(&str) -> bool,
    pub derived: HashMap<String, (String, String)>,
    pub assigned: HashSet<String>,
    pub eval_strings: bool,
    pub skip_assigned_original_hits: bool,
}

lre!(re_aht_sub, r"\$\([^()]*\)", "");
lre!(re_paren_sub, r"(?<![$\\])\([^()]*(?<!\\)\)", "");
lre!(re_btick, r"(?<!\\)`[^`]*`", "");
lre!(re_amp, r"(?<![<>&])&(?![<>&])", "");
lre!(re_exec, r"(?:^|\s)-(?:exec|ok)(?:dir)?\s+", "");
lre!(re_kbr, r#"^[\uE020"']*\$\{([A-Za-z_][A-Za-z0-9_]*|[0-9]+|[@*])(?:[%#/,^?](?:[^{}]|\{[^{}]*\})*|:[0-9](?:[^{}]|\{[^{}]*\})*|:?\+(?:[^{}]|\{[^{}]*\})*|:?=(?:["']{2}|"?\$\{?[A-Za-z_][A-Za-z0-9_]*\}?"?)?|:?[-=]["']?\/[/.]*["']?)\}[\uE020"']*\\?\/(?:[*?[{]|\$|\/|["']|\uE020|$)"#, "");
lre!(re_sbr, r#"^[\uE020"']*\$(?:\{(?:[0-9]+|[@*!])(?::?-(?:["']{2}|"?\$\{?[A-Za-z_][A-Za-z0-9_]*\}?"?)?)?\}|[0-9@*!])[\uE020"']*\\?\/(?:[*?[{]|\$|\/|["']|\uE020|$)"#, "");
lre!(re_nbr, r"^-(?:exec|execdir|ok|okdir|name|iname|path|ipath|regex|prune|type|maxdepth|mindepth|newer|mtime|mmin|size|print0?|delete|o|a|not|and|or)$", "");

fn ygt(e: &str, o: bool, s: u32, g: bool, h: bool, y: &St) -> Option<Hit> {
    lre!(re_crlf, r"\\\r?\n", "");
    let r = re_crlf().replace_all(e, " ");
    let a0 = if g { bbr(&r) } else { r.clone() };
    let mut a = re_btick().replace_all(&a0, &ZFE.to_string()).trim_start().to_string();
    while a.starts_with('(') || a.starts_with('{') {
        a = a[1..].trim_start().to_string();
    }
    let mut u = String::new();
    while u != a {
        u = a.clone();
        a = re_paren_sub().replace_all(&re_aht_sub().replace_all(&a, &ZFE.to_string()), &ZFE.to_string());
    }
    a = re_amp().replace_all(&a, ";");
    lre!(re_split, r"[;|\n\r]|&&", "");
    // split on the separators (JS `String.split` with a regex)
    let mut pieces: Vec<String> = Vec::new();
    let mut last = 0;
    for (ms, me) in re_split().find_all(&a) {
        pieces.push(sub(&a, last, ms).to_string());
        last = me;
    }
    pieces.push(sub(&a, last, a.len()).to_string());
    for piece in pieces {
        let z = piece.trim_start_matches(|c: char| c.is_whitespace() || c == ZFE).to_string();
        let zz = wvn(&z, y.eval_strings);
        let mut te: Vec<Wv> = zz.into_iter().collect();
        for m in re_exec().captures_all(&z) {
            if te.len() >= 8 {
                break;
            }
            let (_, me) = m[0].unwrap();
            if let Some(mut le) = wvn(sub(&z, me, z.len()), y.eval_strings) {
                let mut se = false;
                let toks = le.tokens.clone();
                let pe = toks.iter().enumerate().position(|(ve, ze)| {
                    let je = qvn(ze);
                    if je == "--" {
                        se = true;
                    }
                    je == "\\;" || je == ";" || je == "\\" || (je == "+" && ve > 0 && qvn(&toks[ve - 1]) == "{}") || (!se && re_nbr().is_match(&je))
                });
                if let Some(pe) = pe {
                    le.tokens.truncate(pe);
                }
                te.push(le);
            }
        }
        for t in &te {
            if let Some(le) = fbr(t, o, h, !g || h, y) {
                return Some(le);
            }
        }
        if g && s < 2 {
            if let Some(x) = dollar_br(&z, s == 0 || o, s + 1, y) {
                return Some(x);
            }
        }
    }
    None
}

fn fbr(e: &Wv, o: bool, _s: bool, g: bool, h: &St) -> Option<Hit> {
    let y = e.command;
    lre!(re_trim, r"(?<![)\]}])[)\]}]+$", "");
    lre!(re_sq_dollar, r"^'[^']*\$", "");
    let r = &e.tokens;
    let mut a = 0;
    while a < r.len() {
        let u = re_trim().replace_all(&r[a], "");
        let skip = u.is_empty() || u.starts_with('-') || (!_s && re_sq_dollar().is_match(&u));
        if skip {
            a += 1;
            continue;
        }
        if re_redir_word().is_match(&u) {
            if re_redir_only().is_match(&u) {
                a += 1;
            }
            a += 1;
            continue;
        }
        let z = h.derived.get(&mcn(&pcn(&u)).unwrap_or_default()).cloned();
        let ze = uqn(&u, h.may_be_unset);
        let te = re_acn().is_match(&u) || (o && re_sbr().is_match(&u));
        lre!(re_var_start, r"\$\{?([A-Za-z_][A-Za-z0-9_]*)", "");
        let name_in = re_var_start().captures(&u).and_then(|c| c.get(1)).map(|m| m.as_str().to_string()).unwrap_or_default();
        let ee = h.assigned.contains(&name_in);
        if te && h.skip_assigned_original_hits && ee {
            a += 1;
            continue;
        }
        let le = re_kbr().captures(&u).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
        let se = match &le {
            Some(l) if h.eval_strings && !h.assigned.contains(l) && l != "HOME" && (o || l.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')) => Some(l.clone()),
            _ => None,
        };
        if te || ze.is_some() || z.is_some() || se.is_some() {
            let pe = lgt(&[gvn(&r[a])]);
            let mut zz: Vec<String> = vec![e.word.clone()];
            zz.extend(r[..r.len().saturating_sub(1)].iter().cloned());
            zz.push(gvn(r.last().unwrap()));
            let ve = lgt(&zz);
            let mut qe = ve.clone();
            if ve.chars().count() > XPE {
                let je: String = ve.chars().take(XPE).collect();
                let upto: Vec<String> = zz.iter().take(a + 2).cloned().collect();
                qe = if lgt(&upto).chars().count() <= XPE { format!("{je}\u{2026}") } else { format!("{je}\u{2026} {pe}") };
            }
            return Some(Hit {
                command: y.to_string(),
                target: pe,
                invocation: qe,
                reparsed: g || e.reparsed,
                root_child: ze,
                unread_expansion_of: se,
                assigned: te && ee,
                derived: z.map(|(value, becomes)| {
                    let v = lre_ws(&value);
                    let v = if v.chars().count() > XPE { format!("{}\u{2026}", v.chars().take(XPE).collect::<String>()) } else { v };
                    (v, becomes)
                }),
            });
        }
        a += 1;
    }
    None
}

fn lre_ws(e: &str) -> String {
    lre!(re_ws, r"[\s\x00-\x1f\x7f-\x9f]+", "");
    re_ws().replace_all(e, " ")
}

lre!(re_lbr, &format!(r#"(?:^|[\s;&|(])(?:[^\s=]*\/)?(?:busybox\s+)?(?:{})\s+(?:(?:--?|\+)[A-Za-z][A-Za-z0-9_-]*(?:\s+[A-Za-z0-9_][A-Za-z0-9_-]*)?\s+)*-[abd-z]*c[a-z]*\s+(?:--\s+)?\$?(["'])"#, "bash|sh|zsh|dash|ksh|mksh|ash|hush|rbash"), "i");

fn dollar_br(e: &str, o: bool, s: u32, g: &St) -> Option<Hit> {
    let h = jpe(e, e.len()).is_none();
    let eb: Vec<char> = e.chars().collect();
    for m in re_lbr().captures_all(e) {
        let (ms, me) = m[0].unwrap();
        if h && jpe(e, ms).is_some() {
            continue;
        }
        let r = e.as_bytes()[m[1].unwrap().0];
        let mut u = e[..me].chars().count() - 1;
        let mut z: Option<char> = None;
        let mut zlist: Vec<(Option<char>, String)> = Vec::new();
        let mut te = String::new();
        let fjc = |u: usize, z: Option<char>| -> bool {
            match z {
                Some('\'') => false,
                None => true,
                Some(_) => matches!(eb.get(u + 1), Some('"' | '\\' | '$' | '`')),
            }
        };
        while u < eb.len() {
            let qe = eb[u];
            if qe == '\\' && fjc(u, z) {
                te.push(qe);
                if let Some(n) = eb.get(u + 1) {
                    te.push(*n);
                }
                u += 2;
                continue;
            }
            if z.is_none() {
                if qe.is_whitespace() {
                    break;
                }
                if qe == '"' || qe == '\'' {
                    if !te.is_empty() {
                        zlist.push((z, std::mem::take(&mut te)));
                    }
                    z = Some(qe);
                    u += 1;
                    continue;
                }
            } else if Some(qe) == z {
                zlist.push((z, std::mem::take(&mut te)));
                z = None;
                u += 1;
                continue;
            }
            te.push(qe);
            u += 1;
        }
        if !te.is_empty() {
            zlist.push((z, te));
        }
        lre!(re_dq_esc, r#"\\(["\\$`])"#, "");
        lre!(re_q10, r"\uE010(?=[A-Za-z_]|\{[A-Za-z_])", "");
        lre!(re_bsdollar, r"(?<!\\)\\+(?=\$)", "");
        let joined: String = zlist
            .iter()
            .map(|(q, text)| match q {
                Some('"') => {
                    let t = re_dq_esc().replace_with(text, |c| {
                        let tt = c.get(1).unwrap().as_str();
                        if tt == "$" { "\u{e010}".to_string() } else { tt.to_string() }
                    });
                    re_bsdollar().replace_all(&re_q10().replace_all(&t, "$"), "")
                }
                Some('\'') => format!("'{text}'"),
                _ => text.clone(),
            })
            .collect();
        let ee = ugt(&joined);
        let byte_u: usize = eb[..u.min(eb.len())].iter().map(|c| c.len_utf8()).sum();
        lre!(re_esc_sp, r"\\ ", "");
        lre!(re_redir_strip, r"(?:^|\s)[\d&]*(?:>>?[|&]?|<<?<?|<>|&>)(?:\S+|\s+\S+)", "");
        lre!(re_tail_semi, r"(?:(?<!\s)\s+)?(?:\\;|\\|\+)\s*$", "");
        let le0 = re_esc_sp().replace_all(sub(e, byte_u, e.len()), "\u{e022}");
        let le1 = re_redir_strip().replace_all(&le0, " ");
        let le = re_tail_semi().replace_all(&le1, "").trim().to_string();
        lre!(re_xargs, r"(?:^|\s)xargs(?:\s+(?!-[In]\b|xargs(?!\S))\S+)*\s*$", "");
        let se = (!le.is_empty() && le.split_whitespace().count() >= 2) || re_xargs().is_match(sub(e, 0, ms));
        let mut pe = ee.clone();
        let ze;
        if r == b'"' {
            if !se {
                pe = pe.replace('\u{e010}', "$");
            }
            ze = o || !se;
        } else {
            lre!(re_sq, r"^'([\s\S]*)'$", "");
            pe = match re_sq().captures(&pe) {
                Some(c) => c.get(1).unwrap().as_str().to_string(),
                None => pe,
            };
            ze = !se;
        }
        if let Some(mut ve) = ygt(&pe, ze, s, true, r == b'"', g) {
            ve.target = ve.target.replace('\u{e010}', "\\$");
            ve.invocation = ve.invocation.replace('\u{e010}', "\\$");
            return Some(ve);
        }
    }
    None
}

lre!(re_ibr, r"(?:^|[;&|(\n])[ \t]*(?:function[ \t]+[A-Za-z_][A-Za-z0-9_]*|[A-Za-z_][A-Za-z0-9_]*[ \t]*\([ \t]*\))", "");
lre!(re_dbr, r#"(?:^|[;&|(\n])[ \t]*set[ \t]+--[ \t]+(?!["']{2}(?:[\s;&|]|$)|["']?\$)[^\s;&|]"#, "");

pub struct IjOpts<'a> {
    pub may_be_unset: &'a dyn Fn(&str) -> bool,
    pub whole_command: Option<&'a str>,
    pub skip_assigned_original_hits: bool,
    pub assignments: Option<Assignments>,
    pub home: &'a str,
}

pub fn ij(e: &str, o: Option<&IjOpts>) -> Option<Hit> {
    lre!(re_rmw, r"\brm(?:dir)?\b", "i");
    if !e.contains('$') || !re_rmw().is_match(e) {
        return None;
    }
    lre!(re_pua, r"[\uE000-\uF8FF]", "");
    let e = re_pua().replace_all(e, "");
    let never = |_: &str| false;
    let assignments = o.map(|o| o.assignments.clone().unwrap_or_else(|| bgt(o.whole_command.unwrap_or(&e), o.home, o.may_be_unset)));
    let mbu = |z: &str| match (&assignments, o) {
        (Some(a), Some(o)) => a.emptied.contains(z) || (!a.set.contains(z) && !lcn(z) && (o.may_be_unset)(z)),
        _ => false,
    };
    let st = match (&assignments, o) {
        (Some(a), Some(o)) => St {
            may_be_unset: &mbu,
            derived: a.derived.clone(),
            assigned: a.set.iter().filter(|n| !a.root_valued.contains(*n)).cloned().collect(),
            eval_strings: true,
            skip_assigned_original_hits: o.skip_assigned_original_hits,
        },
        _ => St { may_be_unset: &never, derived: HashMap::new(), assigned: HashSet::new(), eval_strings: false, skip_assigned_original_hits: false },
    };
    let g = !re_ibr().is_match(&oq(&e, true)) && !re_dbr().is_match(&oq(&e, false));
    let h = super::readonly::le(&e);
    for y in &h {
        if let Some(r) = ygt(y, g, 0, true, false, &st) {
            return Some(r);
        }
    }
    for y in &h {
        if let Some(r) = ygt(y, false, 0, false, false, &st) {
            return Some(r);
        }
    }
    None
}

pub fn yyt(e: &str, skip_assigned: bool, whole: &str, home: &str, assignments: Option<Assignments>) -> Option<Hit> {
    let unset = |n: &str| match crate::runtime_env::var(n) {
        Ok(v) => v.is_empty(),
        Err(_) => true,
    };
    let o = IjOpts { may_be_unset: &unset, whole_command: Some(whole), skip_assigned_original_hits: skip_assigned, assignments, home };
    ij(e, Some(&o))
}
