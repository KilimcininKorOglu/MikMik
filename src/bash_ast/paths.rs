use super::analyze::has_placeholder;
use super::jsre::lre;

pub fn op_kind(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "cd" | "ls" | "find" | "cat" | "head" | "tail" | "sort" | "uniq" | "wc" | "cut" | "paste" | "column" | "tr" | "file" | "stat" | "diff" | "awk"
        | "gawk" | "mawk" | "nawk" | "strings" | "hexdump" | "od" | "base64" | "nl" | "tac" | "man" | "rev" | "fold" | "expand" | "unexpand" | "fmt"
        | "comm" | "cmp" | "pr" | "numfmt" | "tsort" | "grep" | "egrep" | "fgrep" | "rg" | "git" | "jq" | "sha256sum" | "sha1sum" | "md5sum" => "read",
        "mkdir" | "touch" => "create",
        "rm" | "rmdir" | "mv" | "cp" | "sed" | "tee" => "write",
        _ => return None,
    })
}

pub fn verb_phrase(cmd: &str) -> &'static str {
    match cmd {
        "cd" => "change directories to",
        "ls" => "list files in",
        "find" => "search files in",
        "mkdir" => "create directories in",
        "touch" => "create or modify files in",
        "rm" => "remove files from",
        "rmdir" => "remove directories from",
        "mv" => "move files to/from",
        "cp" => "copy files to/from",
        "cat" => "concatenate files from",
        "head" => "read the beginning of files from",
        "tail" => "read the end of files from",
        "sort" => "sort contents of files from",
        "uniq" => "filter duplicate lines from files in",
        "wc" => "count lines/words/bytes in files from",
        "cut" => "extract columns from files in",
        "paste" => "merge files from",
        "column" => "format files from",
        "tr" => "transform text from files in",
        "file" => "examine file types in",
        "stat" => "read file stats from",
        "diff" => "compare files from",
        "awk" | "gawk" | "mawk" | "nawk" => "process text from files in",
        "strings" => "extract strings from files in",
        "hexdump" => "display hex dump of files from",
        "od" => "display octal dump of files from",
        "base64" => "encode/decode files from",
        "nl" => "number lines in files from",
        "tac" => "read files (reversed) from",
        "man" => "read manual page files from",
        "rev" => "read files (reversed lines) from",
        "fold" => "wrap lines of files from",
        "expand" => "convert tabs in files from",
        "unexpand" => "convert spaces in files from",
        "fmt" => "reformat files from",
        "comm" | "cmp" => "compare files from",
        "pr" => "paginate files from",
        "numfmt" => "reformat numbers in files from",
        "tsort" => "sort files from",
        "grep" | "egrep" | "fgrep" | "rg" => "search for patterns in files from",
        "sed" => "edit files in",
        "git" => "access files with git from",
        "jq" => "process JSON from files in",
        "sha256sum" => "compute SHA-256 checksums for files in",
        "sha1sum" => "compute SHA-1 checksums for files in",
        "md5sum" => "compute MD5 checksums for files in",
        "tee" => "write to files in",
        _ => "access files in",
    }
}

pub fn command_name(e: &str) -> Option<String> {
    if e.is_empty() {
        return None;
    }
    let o = e.rsplit(['/', '\\']).next().unwrap_or(e);
    if ["rm", "rmdir", "tee", "cp", "mv"].contains(&o) {
        return Some(o.to_string());
    }
    let s = o.to_lowercase();
    let s = s.strip_suffix(".exe").unwrap_or(&s);
    if s == "tee" || s == "cp" || s == "mv" {
        return Some(s.to_string());
    }
    Some(e.to_string())
}

pub fn is_path_command(name: &str) -> bool {
    op_kind(name).is_some()
}

fn ms(e: &[String]) -> Vec<String> {
    let (mut after, mut seen) = (false, false);
    let mut out = Vec::new();
    for h in e {
        if after || seen {
            out.push(h.clone());
        } else if h == "--" {
            after = true;
        } else if h == "-" || !h.starts_with('-') {
            out.push(h.clone());
            seen = true;
        }
    }
    out
}

struct FlagSpec {
    boolean_short: &'static str,
    valued_short: &'static str,
    attached_short: &'static str,
    boolean_long: &'static [&'static str],
    valued_long: &'static [&'static str],
    attached_long: &'static [&'static str],
}

fn with_grammar(spec: &FlagSpec, e: &[String]) -> Vec<String> {
    let kind = |s: &str| -> &'static str {
        if s.starts_with("--") {
            if s.contains('=') {
                return "attached";
            }
            if spec.boolean_long.contains(&s) {
                return "boolean";
            }
            if spec.attached_long.contains(&s) {
                return "attached";
            }
            return if spec.valued_long.contains(&s) { "valued" } else { "unknown" };
        }
        lre!(re_num, r"^-\d+$", "");
        if re_num().is_match(s) {
            return "attached";
        }
        let chars: Vec<char> = s.chars().collect();
        for g in 1..chars.len() {
            let h = chars[g];
            if spec.boolean_short.contains(h) {
                continue;
            }
            if spec.attached_short.contains(h) {
                return "attached";
            }
            if !spec.valued_short.contains(h) {
                return "unknown";
            }
            return if g == chars.len() - 1 { "valued" } else { "attached" };
        }
        "boolean"
    };
    let (mut out, mut dd, mut seen, mut flags) = (Vec::new(), false, false, true);
    let mut a = 0;
    while a < e.len() {
        let u = &e[a];
        if dd || seen {
            out.push(u.clone());
        } else if u == "--" {
            dd = true;
        } else if u != "-" && u.starts_with('-') {
            if flags {
                match kind(u) {
                    "valued" => a += 1,
                    "unknown" => flags = false,
                    _ => {}
                }
            }
        } else {
            out.push(u.clone());
            seen = true;
        }
        a += 1;
    }
    out
}

fn cut_like(name: &str, e: &[String]) -> Vec<String> {
    let spec = match name {
        "cut" => FlagSpec { boolean_short: "nswz", valued_short: "bcdf", attached_short: "", boolean_long: &["--complement", "--only-delimited", "--zero-terminated"], valued_long: &["--bytes", "--characters", "--delimiter", "--fields", "--output-delimiter"], attached_long: &[] },
        "paste" => FlagSpec { boolean_short: "sz", valued_short: "d", attached_short: "", boolean_long: &["--serial", "--zero-terminated"], valued_long: &["--delimiters"], attached_long: &[] },
        "column" => FlagSpec { boolean_short: "txdemLJhV", valued_short: "cosNOClEHRTWrip", attached_short: "", boolean_long: &["--table", "--fillrows", "--table-noheadings", "--table-header-repeat", "--table-maxout", "--keep-empty-lines", "--json"], valued_long: &["--separator", "--output-separator", "--output-width", "--table-name", "--table-order", "--table-column", "--table-columns", "--table-columns-limit", "--table-noextreme", "--table-hide", "--table-right", "--table-truncate", "--table-wrap", "--tree", "--tree-id", "--tree-parent"], attached_long: &[] },
        "tac" => FlagSpec { boolean_short: "br", valued_short: "s", attached_short: "", boolean_long: &["--before", "--regex"], valued_long: &["--separator"], attached_long: &[] },
        "fold" => FlagSpec { boolean_short: "bs", valued_short: "w", attached_short: "", boolean_long: &["--bytes", "--spaces"], valued_long: &["--width"], attached_long: &[] },
        "expand" => FlagSpec { boolean_short: "i", valued_short: "t", attached_short: "", boolean_long: &["--initial"], valued_long: &["--tabs"], attached_long: &[] },
        "unexpand" => FlagSpec { boolean_short: "af", valued_short: "t", attached_short: "", boolean_long: &["--all", "--first-only"], valued_long: &["--tabs"], attached_long: &[] },
        "fmt" => FlagSpec { boolean_short: "csumn", valued_short: "wgdl", attached_short: "", boolean_long: &["--crown-margin", "--split-only", "--tagged-paragraph", "--uniform-spacing"], valued_long: &["--width", "--goal", "--prefix"], attached_long: &[] },
        "comm" => FlagSpec { boolean_short: "123iz", valued_short: "", attached_short: "", boolean_long: &["--check-order", "--nocheck-order", "--total", "--zero-terminated"], valued_long: &["--output-delimiter"], attached_long: &[] },
        "cmp" => FlagSpec { boolean_short: "blsvxzh", valued_short: "", attached_short: "", boolean_long: &["--print-bytes", "--verbose", "--quiet", "--silent"], valued_long: &["--ignore-initial", "--bytes"], attached_long: &[] },
        "pr" => FlagSpec { boolean_short: "acdFfJmprtTv", valued_short: "hlwWoND", attached_short: "einsS", boolean_long: &["--across", "--show-control-chars", "--double-space", "--form-feed", "--join-lines", "--merge", "--no-file-warnings", "--omit-header", "--omit-pagination", "--show-nonprinting"], valued_long: &["--header", "--length", "--width", "--page-width", "--indent", "--first-line-number", "--date-format", "--columns"], attached_long: &["--expand-tabs", "--output-tabs", "--number-lines", "--separator", "--sep-string"] },
        _ => FlagSpec { boolean_short: "z", valued_short: "d", attached_short: "", boolean_long: &["--grouping", "--zero-terminated", "--debug"], valued_long: &["--from", "--to", "--from-unit", "--to-unit", "--format", "--padding", "--delimiter", "--field", "--round", "--suffix", "--invalid"], attached_long: &["--header"] },
    };
    with_grammar(&spec, e)
}

fn attached_value(e: &str, names: &[&str]) -> Option<String> {
    if !e.starts_with('-') {
        return None;
    }
    if let Some(s) = e.find('=') {
        if names.contains(&&e[..s]) {
            return Some(e[s + 1..].to_string());
        }
        return None;
    }
    for g in names {
        if g.len() == 2 && g.starts_with('-') && e.starts_with(g) && e != *g {
            return Some(e[2..].to_string());
        }
    }
    None
}

fn grep_operands(e: &[String], valued: &[&str], default: &[&str]) -> Vec<String> {
    lre!(re_clustered_f, r"^-[a-zA-Z]*f$", "");
    let (mut g, mut h, mut y, mut r) = (Vec::<String>::new(), false, false, false);
    let mut a = 0;
    while a < e.len() {
        let u = &e[a];
        if !y && !r && u == "--" {
            y = true;
            a += 1;
            continue;
        }
        if !y && !r && u != "-" && u.starts_with('-') {
            let z = u.find('=');
            let name = match z { Some(z) => &u[..z], None => u.as_str() };
            if ["-e", "--regexp", "-f", "--file"].contains(&name) {
                h = true;
                if name == "-f" || name == "--file" {
                    let te = match z { Some(z) => Some(u[z + 1..].to_string()), None => e.get(a + 1).cloned() };
                    if let Some(te) = te.filter(|t| !t.is_empty()) {
                        g.push(te);
                    }
                }
            }
            if re_clustered_f().is_match(name) && name != "-f" && z.is_none() && e.get(a + 1).is_some() {
                h = true;
                g.push(e[a + 1].clone());
                a += 2;
                continue;
            }
            if ["--exclude-from", "--include-from", "--ignore-file"].contains(&name) {
                let te = match z { Some(z) => Some(u[z + 1..].to_string()), None => e.get(a + 1).cloned() };
                if let Some(te) = te.filter(|t| !t.is_empty()) {
                    g.push(te);
                }
                if z.is_none() {
                    a += 1;
                }
                a += 1;
                continue;
            }
            if z.is_none() {
                if let Some(te) = attached_value(u, &["-f", "--file"]) {
                    h = true;
                    g.push(te);
                    a += 1;
                    continue;
                }
                if u.len() > 2 && u.starts_with("-e") {
                    h = true;
                    a += 1;
                    continue;
                }
            }
            if valued.contains(&name) && z.is_none() {
                a += 1;
            }
            a += 1;
            continue;
        }
        if r && !y {
            if let Some(z) = attached_value(u, &["-f", "--file"]) {
                g.push(z);
            }
        }
        r = true;
        if !h {
            h = true;
            a += 1;
            continue;
        }
        g.push(u.clone());
        a += 1;
    }
    if g.is_empty() { default.iter().map(|s| s.to_string()).collect() } else { g }
}

fn grep_paths(e: &[String]) -> Vec<String> {
    let s = grep_operands(
        e,
        &["-e", "--regexp", "-f", "--file", "--exclude", "--include", "--exclude-dir", "--include-dir", "-m", "--max-count", "-A", "--after-context", "-B", "--before-context", "-C", "--context"],
        &[],
    );
    if s.is_empty() && e.iter().any(|g| ["-r", "-R", "--recursive"].contains(&g.as_str())) {
        return vec![".".to_string()];
    }
    s
}

fn awk_paths(e: &[String]) -> Vec<String> {
    let o = ["-F", "--field-separator", "-v", "--assign", "-e", "--source"];
    let s = ["-f", "--file", "-E", "--exec"];
    let (mut g, mut h, mut y, mut r) = (Vec::<String>::new(), false, false, false);
    let mut a = 0;
    while a < e.len() {
        let u = &e[a];
        if !h && !r && u == "--" {
            h = true;
            a += 1;
            continue;
        }
        if !h && !r && u != "-" && u.starts_with('-') {
            let z = u.find('=');
            let name = match z { Some(z) => &u[..z], None => u.as_str() };
            if o.contains(&name) {
                if name == "-e" || name == "--source" {
                    y = true;
                }
                if z.is_none() {
                    a += 1;
                }
                a += 1;
                continue;
            }
            if s.contains(&name) {
                y = true;
                if let Some(z) = z {
                    g.push(u[z + 1..].to_string());
                } else if let Some(te) = e.get(a + 1) {
                    g.push(te.clone());
                    a += 1;
                }
                a += 1;
                continue;
            }
            a += 1;
            continue;
        }
        if r && !h {
            if let Some(z) = attached_value(u, &["-f", "--file", "-E", "--exec"]) {
                g.push(z);
            }
        }
        r = true;
        if !y {
            y = true;
            a += 1;
            continue;
        }
        g.push(u.clone());
        a += 1;
    }
    g
}

fn sed_paths(e: &[String]) -> Vec<String> {
    let (mut o, mut s, mut g, mut h, mut y) = (Vec::<String>::new(), false, false, false, false);
    let mut r = 0;
    while r < e.len() {
        if s {
            s = false;
            r += 1;
            continue;
        }
        let a = &e[r];
        if a.is_empty() {
            r += 1;
            continue;
        }
        if !h && !y && a == "--" {
            h = true;
            r += 1;
            continue;
        }
        if !h && !y && a != "-" && a.starts_with('-') {
            if a == "-f" || a == "--file" {
                if let Some(u) = e.get(r + 1).filter(|u| !u.is_empty()) {
                    o.push(u.clone());
                    s = true;
                }
                g = true;
            } else if a == "-e" || a == "--expression" {
                s = true;
                g = true;
            } else if a.contains('e') || a.contains('f') {
                g = true;
            }
            r += 1;
            continue;
        }
        y = true;
        if !g {
            g = true;
            r += 1;
            continue;
        }
        o.push(a.clone());
        r += 1;
    }
    o
}

fn jq_paths(e: &[String]) -> Vec<String> {
    let s = ["-e", "--expression", "--arg", "--argjson", "--args", "--jsonargs", "-L", "--library-path", "--indent", "--tab"];
    let (mut o, mut g, mut h) = (Vec::<String>::new(), false, false);
    let mut y = 0;
    while y < e.len() {
        let r = &e[y];
        if !h && r == "--" {
            h = true;
            y += 1;
            continue;
        }
        if !h && r.starts_with('-') {
            let a = r.find('=');
            let u = match a { Some(a) => &r[..a], None => r.as_str() };
            if u == "-e" || u == "--expression" {
                g = true;
            }
            if u == "-f" || u == "--from-file" {
                g = true;
                if let Some(a) = a {
                    o.push(r[a + 1..].to_string());
                } else if let Some(z) = e.get(y + 1) {
                    o.push(z.clone());
                    y += 1;
                }
                y += 1;
                continue;
            }
            if u == "--slurpfile" || u == "--rawfile" {
                if let Some(z) = e.get(y + 2) {
                    o.push(z.clone());
                }
                y += 3;
                continue;
            }
            if s.contains(&u) && a.is_none() {
                y += 1;
            }
            y += 1;
            continue;
        }
        if !g {
            g = true;
            y += 1;
            continue;
        }
        o.push(r.clone());
        y += 1;
    }
    o
}

fn find_paths(e: &[String]) -> Vec<String> {
    lre!(re_find_valued, r"^-newer[acmBt][acmtB]$", "");
    let s = ["-newer", "-anewer", "-cnewer", "-mnewer", "-samefile", "-path", "-wholename", "-ilname", "-lname", "-ipath", "-iwholename"];
    let (mut o, mut h, mut y) = (Vec::<String>::new(), false, false);
    let mut z = 0;
    while z < e.len() {
        let te = &e[z];
        if te.is_empty() {
            z += 1;
            continue;
        }
        if y {
            o.push(te.clone());
            z += 1;
            continue;
        }
        if te == "--" {
            y = true;
            z += 1;
            continue;
        }
        if te.starts_with('-') {
            if ["-H", "-L", "-P"].contains(&te.as_str()) {
                z += 1;
                continue;
            }
            h = true;
            if s.contains(&te.as_str()) || re_find_valued().is_match(te) {
                if let Some(next) = e.get(z + 1).filter(|n| !n.is_empty()) {
                    o.push(next.clone());
                    z += 1;
                }
            }
            z += 1;
            continue;
        }
        if !h {
            o.push(te.clone());
        }
        z += 1;
    }
    if o.is_empty() {
        o.push(".".to_string());
    }
    // Paths named by predicates after the starting points (`-newer FILE`, `-fprint FILE`, `-f FILE`).
    let mut extra: Vec<String> = Vec::new();
    lre!(re_find_f, r"^-[EHLPXdsx]*(?:f.*)?$", "s");
    lre!(re_find_f_val, r"f(.*)$", "s");
    let mut a = 0;
    while re_find_f().is_match(e.get(a).map(String::as_str).unwrap_or("")) {
        if let Some(c) = re_find_f_val().captures(e.get(a).map(String::as_str).unwrap_or("")) {
            let v = c.get(1).map(|m| m.as_str()).unwrap_or("");
            if v.is_empty() {
                a += 1;
                extra.push(e.get(a).cloned().unwrap_or_default());
            } else {
                extra.push(v.to_string());
            }
        }
        a += 1;
    }
    lre!(re_not_pred, r"^(?:-|[(!]$)", "");
    while !re_not_pred().is_match(e.get(a).map(String::as_str).unwrap_or("-")) {
        extra.push(e.get(a).cloned().unwrap_or_default());
        a += 1;
    }
    let mut u = true;
    let mut zz = true;
    lre!(re_f_attached, r"^-[EHLPXdsx]*f(.+)$", "s");
    lre!(re_head_ok, r"^(?:-[EHLPXdsx]*(?:[DOf].*)?|[^-(!].*)$", "s");
    lre!(re_exec, r"^-(?:exec|ok)(?:dir)?$", "");
    lre!(re_f_pred, r"^-(?:[EHLPXdsx]*f|Bnewer|files0-from)$", "");
    lre!(re_skip_next, r"^-(?:fls|fprint0?|limit|[aBcm]?since|S)$", "");
    lre!(re_depth_exit, r"^-(?:depth|exit)$", "");
    lre!(re_signed_int, r"^[-+]?\d+$", "");
    lre!(re_flagish, r"^(?:-.+|[(!])$", "s");
    let mut i = 0;
    while i < e.len() {
        let te = e[i].clone();
        let nx = e.get(i + 1).cloned().unwrap_or_default();
        zz = zz && u && te.starts_with('-');
        let le = if zz { re_f_attached().captures(&te).and_then(|c| c.get(1).map(|m| m.as_str().to_string())) } else { None };
        if let Some(le) = le.as_ref().filter(|l| !l.is_empty()) {
            extra.push(le.clone());
            extra.push(nx.clone());
        }
        u = u && re_head_ok().is_match(&te);
        if re_exec().is_match(&te) {
            loop {
                i += 1;
                if !(i < e.len() && e[i] != ";" && !(e[i] == "+" && i > 0 && e[i - 1].contains("{}"))) {
                    break;
                }
            }
        } else if re_f_pred().is_match(&te) || s.contains(&te.as_str()) || re_find_valued().is_match(&te) {
            extra.push(nx);
            i += 1;
        } else if te == "-fprintf" {
            if le.as_ref().is_some_and(|l| !l.is_empty()) {
                extra.push(e.get(i + 2).cloned().unwrap_or_default());
            }
            i += 2;
        } else if find_operand_flag(&te) || re_skip_next().is_match(&te) || (re_depth_exit().is_match(&te) && re_signed_int().is_match(&nx)) {
            i += 1;
        } else if !re_flagish().is_match(&te) && (u || !(te == ")" || te == ",")) {
            extra.push(te);
        }
        i += 1;
    }
    let mut dedup: Vec<String> = Vec::new();
    for x in extra {
        if x.is_empty() || o.contains(&x) || dedup.contains(&x) {
            continue;
        }
        dedup.push(x);
    }
    if !dedup.is_empty() {
        o.extend(dedup);
    }
    o
}

fn find_operand_flag(s: &str) -> bool {
    const FLAGS: &[&str] = &[
        "-name", "-iname", "-path", "-ipath", "-lname", "-ilname", "-regex", "-iregex", "-wholename", "-iwholename", "-samefile", "-newer",
        "-anewer", "-cnewer", "-mnewer", "-perm", "-user", "-group", "-uid", "-gid", "-size", "-type", "-xtype", "-fstype", "-inum", "-links",
        "-used", "-context", "-amin", "-cmin", "-mmin", "-atime", "-ctime", "-mtime", "-mindepth", "-maxdepth", "-printf", "-regextype", "-D",
        "-f", "-flags", "-Bnewer", "-Btime", "-Bmin", "-files0-from", "-xattrname",
    ];
    lre!(re_newer, r"^-newer[aBcm][aBcmt]$", "");
    lre!(re_gn, r"^-(?:[EHLPXdsx]*D|f|[dsx]*[EHLPX][EHLPXdsx]*f)$", "");
    FLAGS.contains(&s) || re_newer().is_match(s) || re_gn().is_match(s)
}

fn man_paths(e: &[String]) -> Vec<String> {
    lre!(re_l, r"^-[^-]", "");
    let o = e.iter().any(|s| s == "--local-file" || (re_l().is_match(s) && s.contains('l')));
    let mut out = Vec::new();
    for (g, s) in e.iter().enumerate() {
        if g > 0 && (e[g - 1] == "-C" || e[g - 1] == "--config-file") {
            out.push(s.clone());
            continue;
        }
        let h = s.find(['\\', '/', '~']);
        let candidates: Vec<String> = if !s.starts_with('-') {
            vec![s.clone()]
        } else {
            let mut v: Vec<String> = Vec::new();
            if let Some(eq) = s.find('=') {
                v.push(s[eq + 1..].to_string());
            }
            if s.len() > 2 && !s.starts_with("--") {
                v.push(s[2..].to_string());
            }
            if h.is_some_and(|h| h > 0) {
                v.push(s[h.unwrap()..].to_string());
            }
            let mut d: Vec<String> = Vec::new();
            for x in v {
                if !d.contains(&x) {
                    d.push(x);
                }
            }
            d
        };
        for r in candidates {
            if r.is_empty() {
                continue;
            }
            if o || r.contains(['/', '\\']) || r.starts_with('~') || r.starts_with('.') {
                out.push(r);
            }
        }
    }
    out
}

fn dev_null_like(e: &str) -> bool {
    ["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"].contains(&e)
}

fn git_paths(e: &[String]) -> Vec<String> {
    let mut dir = String::new();
    let mut i = 0;
    let valued = ["-C", "-c", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env", "--attr-source", "--shallow-file"];
    let mut options: Vec<(String, Option<String>)> = Vec::new();
    while i < e.len() && e[i].starts_with('-') {
        let g = e[i].clone();
        i += 1;
        if valued.contains(&g.as_str()) && i < e.len() {
            options.push((g, Some(e[i].clone())));
            i += 1;
        } else {
            options.push((g, None));
        }
    }
    let join = |dir: &str, z: &str| if dir.is_empty() { z.to_string() } else { format!("{}/{}", dir.trim_end_matches('/'), z) };
    let absolute = |z: &str| z.starts_with('/') || z.starts_with('~');
    for (opt, value) in &options {
        if let Some(v) = opt.strip_prefix("--work-tree=") {
            dir = if absolute(v) { v.to_string() } else { join(&dir, v) };
        } else if let Some(v) = value {
            if opt == "-C" || opt == "--work-tree" {
                dir = if absolute(v) { v.clone() } else { join(&dir, v) };
            }
        }
    }
    let y = |z: &str| if dir.is_empty() || absolute(z) { z.to_string() } else { join(&dir, z) };
    let r: Vec<String> = e.iter().skip(i + 1).cloned().collect();
    match e.get(i).map(String::as_str) {
        Some("grep") => {
            let z = grep_operands(&r, &["-e", "--regexp", "-f", "--file", "-A", "--after-context", "-B", "--before-context", "-C", "--context", "-m", "--max-count", "--max-depth", "--threads"], &[]);
            if z.is_empty() { vec![if dir.is_empty() { ".".to_string() } else { dir }] } else { z.iter().map(|s| y(s)).collect() }
        }
        Some("diff") => {
            let (mut a, mut u) = (Vec::new(), false);
            for z in &r {
                if !u && z == "--" {
                    u = true;
                } else if u || z == "-" || !z.starts_with('-') {
                    let zz = y(z);
                    if !is_standard_stream(&zz) {
                        a.push(zz);
                    }
                }
            }
            a
        }
        _ => vec![],
    }
}

pub fn is_standard_stream(e: &str) -> bool {
    lre!(re_fd, r"^/dev/fd/\d+$", "");
    lre!(re_proc, r"^/proc/self/fd/[0-2]$", "");
    ["/dev/null", "/dev/stdin", "/dev/stdout", "/dev/stderr", "/dev/tty"].contains(&e) || re_fd().is_match(e) || re_proc().is_match(e)
}

pub fn path_args(cmd: &str, args: &[String], home: &str) -> Vec<String> {
    match cmd {
        "cd" => {
            let o = ms(args);
            if o.is_empty() {
                return if args.last().map(String::as_str) == Some("-") { vec!["-".into()] } else { vec![home.to_string()] };
            }
            vec![o[0].clone()]
        }
        "ls" => {
            let o = ms(args);
            if o.is_empty() { vec![".".into()] } else { o }
        }
        "find" => find_paths(args),
        "mkdir" | "touch" | "rm" | "rmdir" | "mv" | "cp" | "cat" | "head" | "tail" | "sort" | "uniq" | "wc" | "file" | "stat" | "diff" | "strings" | "hexdump"
        | "od" | "base64" | "nl" | "sha256sum" | "sha1sum" | "md5sum" | "rev" | "tsort" => ms(args),
        "cut" | "paste" | "column" | "tac" | "fold" | "expand" | "unexpand" | "fmt" | "comm" | "cmp" | "pr" | "numfmt" => cut_like(cmd, args),
        "awk" | "gawk" | "mawk" | "nawk" => awk_paths(args),
        "tee" => ms(args).into_iter().filter(|p| !dev_null_like(p)).collect(),
        "tr" => {
            let o = args.iter().any(|g| g == "-d" || g == "--delete" || (g.starts_with('-') && g.contains('d')));
            let m = ms(args);
            m.into_iter().skip(if o { 1 } else { 2 }).collect()
        }
        "grep" | "egrep" | "fgrep" => grep_paths(args),
        "man" => man_paths(args),
        "rg" => grep_operands(
            args,
            &["-e", "--regexp", "-f", "--file", "-t", "--type", "-T", "--type-not", "-g", "--glob", "-m", "--max-count", "--max-depth", "-r", "--replace", "-A", "--after-context", "-B", "--before-context", "-C", "--context"],
            &["."],
        ),
        "sed" => sed_paths(args),
        "jq" => jq_paths(args),
        "git" => git_paths(args),
        _ => vec![],
    }
}

pub fn unresolved(e: &str) -> bool {
    has_placeholder(e)
}

fn glob_index(e: &str) -> Option<usize> {
    e.char_indices().find_map(|(at, c)| match c {
        '*' | '?' => Some(at),
        '[' if e[at + 1..].contains(']') => Some(at),
        _ => None,
    })
}

pub const TILDE_MESSAGE: &str = "Tilde expansion variants (~user, ~+, ~-) in paths require manual approval";
pub const SHELL_EXPANSION_MESSAGE: &str = "Shell expansion syntax in paths requires manual approval";
pub const BRACE_MESSAGE: &str = "Brace characters in write target require manual approval \u{2014} bash may brace-expand to paths outside the working directory";
pub const GLOB_MESSAGE: &str = "Glob patterns are not allowed in write operations. Please specify an exact file path.";

/// 2.1.341 (346 pool @84,954,710): Git Bash can follow a shortcut (`.lnk`), a
/// `desktop.ini` or `Thumbs.db` as a link, so a write, move or delete of one
/// may land somewhere else.
pub const GIT_BASH_LINK_MESSAGE: &str = "This command uses a file that may be, or become, a link that Git Bash follows";

/// Whether a write target is a name Git Bash on Windows may follow as a link
/// (346 pool `\.lnk[^.]*$` @89,465,642, `\b(?:desktop\.ini|thumbs\.db)\b`
/// @89,894,594). Windows names are compared without letter case.
pub fn git_bash_link_name(path: &str) -> bool {
    super::jsre::checked(|| git_bash_link_name_inner(path)).unwrap_or(true)
}

fn git_bash_link_name_inner(path: &str) -> bool {
    lre!(re_shortcut, r"\.lnk[^.]*$", "i");
    lre!(re_system_file, r"\b(?:desktop\.ini|thumbs\.db)\b", "i");
    // A shortcut can be an intermediate directory, not just the last name.
    path.split(['/', '\\']).any(|part| {
        let part = part.trim_end_matches([' ', '.']);
        (part.len() > 255 && part.encode_utf16().nth(255).is_some())
            || re_shortcut().is_match(part)
            || re_system_file().is_match(part)
    })
}

/// The Windows-only ask for a write, move or delete of such a name.
pub fn git_bash_link_refusal(path: &str) -> Option<&'static str> {
    (crate::platform::platform() == crate::platform::Platform::Windows && git_bash_link_name(path)).then_some(GIT_BASH_LINK_MESSAGE)
}

/// The first write, move or delete operand of `argv` that Git Bash on
/// Windows may follow as a link.
pub fn link_operand_refusal(argv: &[String], home: &str) -> Option<&'static str> {
    if crate::platform::platform() != crate::platform::Platform::Windows {
        return None;
    }
    git_bash_link_operand(argv, home)
}

fn git_bash_link_operand(argv: &[String], home: &str) -> Option<&'static str> {
    let peeled = super::readonly::gz(argv);
    let executable = peeled.first()?.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    let name = executable.strip_suffix(".exe").unwrap_or(&executable);
    let args = &peeled[1..];
    if name == "dd" {
        return args.iter().any(|arg| arg.strip_prefix("of=").is_some_and(git_bash_link_name)).then_some(GIT_BASH_LINK_MESSAGE);
    }
    let operands = match name {
        "unlink" | "truncate" | "install" | "ln" => ms(args),
        _ if op_kind(name)? != "read" => path_args(name, args, home),
        _ => return None,
    };
    if matches!(name, "cp" | "mv" | "install" | "ln") && args.iter().any(|arg| {
        arg.strip_prefix("--target-directory=").or_else(|| arg.strip_prefix("-t")).is_some_and(git_bash_link_name)
    }) {
        return Some(GIT_BASH_LINK_MESSAGE);
    }
    operands.iter().any(|operand| git_bash_link_name(operand)).then_some(GIT_BASH_LINK_MESSAGE)
}

pub(crate) fn git_bash_link_check(command: &str) -> Option<&'static str> {
    use super::analyze::{analyze, Outcome};
    let Outcome::Simple(simple) = analyze(command) else {
        return git_bash_link_name(command).then_some("This command is too complex to check for files that Git Bash follows as links");
    };
    for part in simple.commands {
        if part.redirects.iter().any(|r| !matches!(r.op.as_str(), "<" | "<<" | "<<<" | "<&") && git_bash_link_name(&r.target)) {
            return Some(GIT_BASH_LINK_MESSAGE);
        }
        if let Some(reason) = git_bash_link_operand(&part.argv, "") {
            return Some(reason);
        }
    }
    None
}

pub fn operand_reason(path: &str, home: &str, op: &str) -> Option<&'static str> {
    let expanded;
    let o: &str = if path == "~" {
        home
    } else if let Some(rest) = path.strip_prefix("~/") {
        expanded = format!("{}/{rest}", home.trim_end_matches('/'));
        &expanded
    } else {
        path
    };
    if o.starts_with('~') {
        return Some(TILDE_MESSAGE);
    }
    if o.contains('$') || o.contains('`') || o.starts_with('=') {
        return Some(SHELL_EXPANSION_MESSAGE);
    }
    let write = op == "write" || op == "create";
    if write && o.contains(['{', '}']) {
        return Some(BRACE_MESSAGE);
    }
    if glob_index(o).is_some() && write {
        return Some(GLOB_MESSAGE);
    }
    None
}

pub fn operand_refusal(argv: &[String], home: &str) -> Option<(&'static str, String, &'static str)> {
    let peeled = super::readonly::gz(argv);
    let first = peeled.first()?;
    let name = command_name(first)?;
    let op = op_kind(&name)?;
    for operand in path_args(&name, &peeled[1..], home) {
        if has_placeholder(&operand) {
            continue;
        }
        if let Some(reason) = operand_reason(&operand, home, op) {
            return Some((reason, operand, op));
        }
    }
    None
}

pub fn cd_arity_ok(args: &[String]) -> bool {
    let (mut dd, mut n) = (false, 0);
    for g in args {
        if !dd {
            if g == "--" {
                dd = true;
                continue;
            }
            if g.starts_with('-') && g != "-" {
                continue;
            }
            dd = true;
        }
        n += 1;
    }
    n <= 1
}

pub fn flags_free(args: &[String]) -> bool {
    !args.iter().any(|o| o.starts_with('-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_and_system_files_are_names_git_bash_may_follow() {
        for path in ["Desktop/App.lnk", "C:/Users/me/Start.LNK", "dir/Thing.exe.lnk", "x.lnk/inner", "Pictures/Thumbs.db", "folder/DESKTOP.INI"] {
            assert!(git_bash_link_name(path), "{path}");
        }
        for path in ["notes.txt", "app.lnk.bak", "links/readme.md", "mythumbs.dbx", "olddesktop.ini"] {
            assert!(!git_bash_link_name(path), "{path}");
        }
    }

    #[test]
    fn git_bash_link_checks_cover_qualified_windows_executables() {
        let check = |words: &[&str]| {
            let argv: Vec<_> = words.iter().map(|word| word.to_string()).collect();
            git_bash_link_operand(&argv, "C:/Users/me")
        };
        assert_eq!(check(&["/usr/bin/RM.EXE", "--", "-App.LNK"]), Some(GIT_BASH_LINK_MESSAGE));
        assert_eq!(check(&[r"C:\Git\usr\bin\touch.exe", "Desktop.ini"]), Some(GIT_BASH_LINK_MESSAGE));
        assert_eq!(check(&["command", "sed.exe", "-i", "s/a/b/", "Thumbs.db"]), Some(GIT_BASH_LINK_MESSAGE));
        assert_eq!(check(&["/usr/bin/cat.exe", "App.lnk"]), None);
        assert_eq!(check(&["rm.exe", "notes.txt"]), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn only_windows_asks_about_a_shortcut_target() {
        let argv = |words: &[&str]| words.iter().map(|word| word.to_string()).collect::<Vec<String>>();
        assert_eq!(git_bash_link_refusal("Desktop/App.lnk"), None);
        assert_eq!(link_operand_refusal(&argv(&["rm", "Desktop/App.lnk"]), "/home/me"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_asks_before_writing_moving_or_deleting_a_shortcut() {
        let argv = |words: &[&str]| words.iter().map(|word| word.to_string()).collect::<Vec<String>>();
        assert_eq!(link_operand_refusal(&argv(&["rm", "Desktop/App.lnk"]), "C:/Users/me"), Some(GIT_BASH_LINK_MESSAGE));
        assert_eq!(link_operand_refusal(&argv(&["mv", "a.txt", "Thumbs.db"]), "C:/Users/me"), Some(GIT_BASH_LINK_MESSAGE));
        assert_eq!(link_operand_refusal(&argv(&["cat", "Desktop/App.lnk"]), "C:/Users/me"), None);
        assert_eq!(link_operand_refusal(&argv(&["rm", "notes.txt"]), "C:/Users/me"), None);
    }
}
