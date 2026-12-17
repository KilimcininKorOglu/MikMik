use super::analyze::{has_placeholder, Cmd};
use super::jsre::{lre, re, Re};
use super::readonly::{le, xd, MAX_COMMAND};

fn flags_within(flags: &[String], allowed: &[&str]) -> bool {
    for s in flags {
        if s.starts_with('-') && !s.starts_with("--") && s.len() > 2 {
            for c in s.chars().skip(1) {
                if !allowed.contains(&format!("-{c}").as_str()) {
                    return false;
                }
            }
        } else if !allowed.contains(&s.as_str()) {
            return false;
        }
    }
    true
}

lre!(re_print_script, r"^(?:\d+|\d+,\d+)?p$", "");

fn sed_flags(argv: &[String]) -> Vec<String> {
    argv[1..].iter().filter(|a| a.starts_with('-') && a.as_str() != "--").cloned().collect()
}

fn print_only(argv: &[String], scripts: &[String]) -> bool {
    if argv.first().map(String::as_str) != Some("sed") {
        return false;
    }
    let h = sed_flags(argv);
    if !flags_within(&h, &["-n", "--quiet", "--silent", "-E", "--regexp-extended", "-r", "-z", "--zero-terminated", "--posix"]) {
        return false;
    }
    let mut quiet = false;
    for a in &h {
        if a == "-n" || a == "--quiet" || a == "--silent" {
            quiet = true;
            break;
        }
        if a.starts_with('-') && !a.starts_with("--") && a.contains('n') {
            quiet = true;
            break;
        }
    }
    if !quiet || scripts.is_empty() {
        return false;
    }
    for a in scripts {
        for z in a.split(';') {
            let z = z.trim();
            if z.is_empty() || !re_print_script().is_match(z) {
                return false;
            }
        }
    }
    true
}

lre!(re_subst_flags, r"^[gpimIM]*[1-9]?[gpimIM]*$", "");

fn substitution_only(argv: &[String], scripts: &[String], has_file_expr: bool, allow_file_writes: bool) -> bool {
    if !allow_file_writes && has_file_expr {
        return false;
    }
    if argv.first().map(String::as_str) != Some("sed") {
        return false;
    }
    let a = sed_flags(argv);
    let mut allowed = vec!["-E", "--regexp-extended", "-r", "--posix"];
    if allow_file_writes {
        allowed.push("-i");
        allowed.push("--in-place");
    }
    if !flags_within(&a, &allowed) {
        return false;
    }
    if scripts.len() != 1 {
        return false;
    }
    let z = scripts[0].trim();
    if !z.starts_with('s') {
        return false;
    }
    let Some(body) = z.strip_prefix("s/") else { return false };
    let chars: Vec<char> = body.chars().collect();
    let (mut slashes, mut last, mut i) = (0, None, 0usize);
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars[i] == '/' {
            slashes += 1;
            last = Some(i);
        }
        i += 1;
    }
    if slashes != 2 {
        return false;
    }
    let tail: String = chars[last.unwrap() + 1..].iter().collect();
    re_subst_flags().is_match(&tail)
}

fn has_extra_operands(argv: &[String]) -> bool {
    let s = &argv[1..];
    let (mut g, mut h) = (0, false);
    let mut y = 0;
    while y < s.len() {
        let r = &s[y];
        if (r == "-e" || r == "--expression") && y + 1 < s.len() {
            h = true;
            y += 2;
            continue;
        }
        if r.starts_with("--expression=") || r.starts_with("-e=") {
            h = true;
            y += 1;
            continue;
        }
        if r.starts_with('-') {
            y += 1;
            continue;
        }
        g += 1;
        if h || g > 1 {
            return true;
        }
        y += 1;
    }
    false
}

fn scripts(argv: &[String]) -> Option<Vec<String>> {
    if argv.first().map(String::as_str) != Some("sed") {
        return Some(vec![]);
    }
    let g = &argv[1..];
    lre!(re_ew, r"^-e[wWe]|^-w[eE]", "");
    if g.iter().any(|h| re_ew().is_match(h)) || g.is_empty() {
        return None;
    }
    let mut o = Vec::new();
    let (mut h, mut y) = (false, false);
    let mut r = 0;
    while r < g.len() {
        let a = &g[r];
        if (a == "-e" || a == "--expression") && r + 1 < g.len() {
            h = true;
            o.push(g[r + 1].clone());
            r += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--expression=") {
            h = true;
            o.push(rest.to_string());
            r += 1;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-e=") {
            h = true;
            o.push(rest.to_string());
            r += 1;
            continue;
        }
        if a.starts_with('-') {
            r += 1;
            continue;
        }
        if !h && !y {
            o.push(a.clone());
            y = true;
            r += 1;
            continue;
        }
        break;
    }
    Some(o)
}

const MULTIPLE_I: &str = "__SED_MULTIPLE_I_FLAGS__";

fn in_place_script(argv: &[String]) -> Option<String> {
    if argv.first().map(String::as_str) != Some("sed") {
        return None;
    }
    lre!(re_er_i, r"^-[Er]+i$", "");
    let s = &argv[1..];
    let idx: Vec<usize> = (0..s.len()).filter(|&r| s[r] == "-i" || re_er_i().is_match(&s[r])).collect();
    if idx.is_empty() {
        return None;
    }
    if idx.len() > 1 {
        return Some(MULTIPLE_I.to_string());
    }
    let h = idx[0];
    let y = s.get(h + 1)?;
    if y.is_empty() || y.starts_with('.') || y.starts_with('-') {
        return None;
    }
    let mut r = h + 2;
    while r < s.len() {
        let a = &s[r];
        if a == "-e" || a == "--expression" {
            return s.get(r + 1).cloned();
        }
        if let Some(rest) = a.strip_prefix("--expression=") {
            return Some(rest.to_string());
        }
        if a.starts_with('-') {
            r += 1;
            continue;
        }
        return Some(a.clone());
    }
    None
}

lre!(re_w1, r"^s\\/.*[wW]", "");

fn dangerous_script(e: &str) -> bool {
    let o = e.trim();
    if o.is_empty() {
        return false;
    }
    if o.chars().any(|c| !c.is_ascii() || c == '\0') {
        return true;
    }
    if o.contains('{') || o.contains('}') || o.contains('\n') || o.contains('\r') {
        return true;
    }
    if let Some(s) = o.find('#') {
        if !(s > 0 && o.as_bytes()[s - 1] == b's') {
            return true;
        }
    }
    lre!(re_bang, r"^!|[/\d$]!", "");
    if re_bang().is_match(o) {
        return true;
    }
    lre!(re_tilde, r"\d\s*~\s*\d|,\s*~\s*\d|\$\s*~\s*\d", "");
    if re_tilde().is_match(o) || o.starts_with(',') {
        return true;
    }
    lre!(re_plus, r",\s*[+-]", "");
    if re_plus().is_match(o) {
        return true;
    }
    lre!(re_bs, r"s\\|\\[|#%@]", "");
    if re_bs().is_match(o) {
        return true;
    }
    lre!(re_bs_w, r"\\/.*[wW]", "");
    lre!(re_slash_ws, r"/[^/]*\s[wWeE]", "");
    if re_bs_w().is_match(o) || re_slash_ws().is_match(o) {
        return true;
    }
    lre!(re_s_slash, r"^s/", "");
    lre!(re_s_full, r"^s/[^/]*/[^/]*/[^/]*$", "");
    if re_s_slash().is_match(o) && !re_s_full().is_match(o) {
        return true;
    }
    lre!(re_s_any, r"^s.", "");
    lre!(re_ends_wxe, r"[wWeE]$", "");
    lre!(re_s_strict, r"^s([^\\\n]).*?\1.*?\1[^wWeE]*$", "");
    if re_s_any().is_match(o) && re_ends_wxe().is_match(o) && !re_s_strict().is_match(o) {
        return true;
    }
    static WRITE_OR_EXEC: std::sync::LazyLock<Vec<Re>> = std::sync::LazyLock::new(|| {
        [
            r"^[wW]\s*\S+",
            r"^\d+\s*[wW]\s*\S+",
            r"^\$\s*[wW]\s*\S+",
            r"^/[^/]*/[IMim]*\s*[wW]\s*\S+",
            r"^\d+,\d+\s*[wW]\s*\S+",
            r"^\d+,\$\s*[wW]\s*\S+",
            r"^/[^/]*/[IMim]*,/[^/]*/[IMim]*\s*[wW]\s*\S+",
            r"^e",
            r"^\d+\s*e",
            r"^\$\s*e",
            r"^/[^/]*/[IMim]*\s*e",
            r"^\d+,\d+\s*e",
            r"^\d+,\$\s*e",
            r"^/[^/]*/[IMim]*,/[^/]*/[IMim]*\s*e",
        ]
        .iter()
        .map(|src| re(src, ""))
        .collect()
    });
    if WRITE_OR_EXEC.iter().any(|pattern| pattern.is_match(o)) {
        return true;
    }
    lre!(re_s_flags, r"s([^\\\n]).*?\1.*?\1(.*?)$", "");
    if let Some(c) = re_s_flags().captures(o) {
        let y = c.get(2).map(|m| m.as_str()).unwrap_or("");
        if y.contains('w') || y.contains('W') || y.contains('e') || y.contains('E') {
            return true;
        }
    }
    lre!(re_y, r"y([^\\\n])", "");
    if re_y().is_match(o) {
        lre!(re_wxe, r"[wWeE]", "");
        if re_wxe().is_match(o) {
            return true;
        }
    }
    false
}

fn plain_command(text: &str) -> bool {
    !xd(text).is_empty() && text.len() <= MAX_COMMAND && !le(text).is_empty()
}

pub fn allowed_with(text: &str, allow_file_writes: bool, source: Option<&Cmd>) -> bool {
    super::jsre::checked(|| allowed_inner(text, allow_file_writes, source)).unwrap_or(false)
}

fn allowed_inner(text: &str, allow_file_writes: bool, source: Option<&Cmd>) -> bool {
    if !plain_command(text) || has_placeholder(text) {
        return false;
    }
    if let Some(cmd) = source {
        if super::analyze::may_glob(cmd) {
            return false;
        }
    }
    let argv = xd(text);
    let Some(scripts) = scripts(&argv) else { return false };
    let has_file_expr = has_extra_operands(&argv);
    let (y, r) = if allow_file_writes {
        (print_only(&argv, &scripts), substitution_only(&argv, &scripts, has_file_expr, true))
    } else {
        (print_only(&argv, &scripts), substitution_only(&argv, &scripts, has_file_expr, false))
    };
    if !y && !r {
        return false;
    }
    if r && scripts.iter().any(|u| u.contains(';')) {
        return false;
    }
    if scripts.iter().any(|u| dangerous_script(u)) {
        return false;
    }
    if let Some(a) = in_place_script(&argv) {
        if a == MULTIPLE_I || dangerous_script(&a) {
            return false;
        }
        let u = a.trim_start();
        lre!(re_sy, r"^[sy][^a-zA-Z0-9]", "");
        lre!(re_lead, r"^[\\$:={]", "");
        lre!(re_addr_cmd, r"^\d+[ \t]*[,!~=aAcCdDegGhHiIlnNpPqQrRsStTwWxyz]", "");
        lre!(re_cmd, r"^[aAcCdDgGhHiIlnNpPqQtTwWxz=]([\s\\;]|$)", "");
        lre!(re_rr, r"^[rR]([\s\\;/]|\.{1,2}/|$)", "");
        lre!(re_re_addr, r"^/(?:[^/\\]|\\.)*/[IMim]*[ \t]*([aAcCdDgGhHiIlnNpPqQtTwWxz=]([\s\\;]|$)|[rR]([\s\\;/]|\.{1,2}/|$)|[sy][^a-zA-Z0-9]|[,!~])", "");
        if re_sy().is_match(u) || re_lead().is_match(u) || re_addr_cmd().is_match(u) || re_cmd().is_match(u) || re_rr().is_match(u) || re_re_addr().is_match(u) {
            return false;
        }
        lre!(re_dots, r"^(\.{1,2}/)+", "");
        let z = re_dots().replace_all(u, "");
        if u.contains(';') || u.contains('[') || u.contains('\\') || z.contains("..") {
            return false;
        }
    }
    true
}

pub fn allowed(text: &str, allow_file_writes: bool) -> bool {
    allowed_with(text, allow_file_writes, None)
}
