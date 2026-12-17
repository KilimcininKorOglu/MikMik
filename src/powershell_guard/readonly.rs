use super::parse::{Element, Parsed, Statement};
use super::rules::{canonical, Fold};
use super::{be, ejr, is_dash, jp, n_we, o_re, q4, res, wcd};
use crate::bash_ast::jsre::re;

pub(crate) const COMMON_SWITCHES: &[&str] = &["-verbose", "-debug"];
const ACTION_PARAMS: &[&str] = &["-erroraction", "-warningaction", "-informationaction", "-progressaction"];
const ACTION_ALIASES: &[&str] = &["-ea", "-wa", "-infa", "-proga"];
const VARIABLE_PARAMS: &[&str] = &["-errorvariable", "-warningvariable", "-informationvariable", "-outvariable", "-pipelinevariable"];
const VARIABLE_ALIASES: &[&str] = &["-ev", "-wv", "-iv", "-ov", "-pv"];

pub(crate) fn common_value_params() -> Vec<&'static str> {
    ACTION_PARAMS.iter().chain(VARIABLE_PARAMS).chain(&["-outbuffer"]).chain(ACTION_ALIASES).copied().collect()
}

fn is_common(e: &str) -> bool {
    COMMON_SWITCHES.contains(&e) || common_value_params().contains(&e)
}

fn action_param(e: &str) -> bool {
    e.chars().count() >= 2 && (ACTION_ALIASES.contains(&e) || ACTION_PARAMS.iter().any(|t| t.starts_with(e)))
}

const ACTIONS: &[&str] = &["silentlycontinue", "0", "stop", "1", "continue", "2", "ignore", "4"];

fn variable_param(e: &str) -> bool {
    e.chars().count() >= 2 && (VARIABLE_ALIASES.contains(&e) || VARIABLE_PARAMS.iter().any(|t| t.starts_with(e)))
}

const SCOPES: &[&str] = &["global", "script", "local", "private", "variable"];

const PREFERENCES: &[&str] = &[
    "psdefaultparametervalues", "confirmpreference", "debugpreference", "erroractionpreference", "errorview", "formatenumerationlimit",
    "informationpreference", "maximumhistorycount", "ofs", "outputencoding", "progresspreference", "psemailserver",
    "psmoduleautoloadingpreference", "psnativecommandargumentpassing", "psnativecommanduseerroractionpreference", "pssessionapplicationname",
    "pssessionconfigurationname", "pssessionoption", "psstyle", "transcript", "verbosepreference", "warningpreference", "whatifpreference",
    "logcommandhealthevent", "logcommandlifecycleevent", "logenginehealthevent", "logenginelifecycleevent", "logproviderhealthevent",
    "logproviderlifecycleevent", "maximumaliascount", "maximumdrivecount", "maximumerrorcount", "maximumfunctioncount", "maximumvariablecount",
];

fn common_lists() -> [Vec<&'static str>; 2] {
    let d: Vec<&'static str> = ACTION_PARAMS.iter().chain(VARIABLE_PARAMS).chain(&["-outbuffer", "-verbose", "-debug"]).copied().collect();
    let y = d.iter().copied().filter(|e| *e != "-progressaction").collect();
    [d, y]
}

fn unique_prefix<'a>(e: &str, t: &[&'a str]) -> Option<&'a str> {
    let mut found = None;
    for s in t {
        if s.starts_with(e) {
            if found.is_some() {
                return None;
            }
            found = Some(*s);
        }
    }
    found
}

fn abbreviates(e: &str, t: &[&str]) -> bool {
    e.chars().count() >= 2 && common_lists().iter().any(|n| unique_prefix(e, n).is_some_and(|s| t.contains(&s)))
}

fn exact_param(e: &str, t: &[&str], n: &[&str]) -> bool {
    if VARIABLE_ALIASES.contains(&e) || ["-ea", "-wa", "-p"].contains(&e) {
        return false;
    }
    t.contains(&e) || abbreviates(e, n)
}

fn exact_variable_param(e: &str) -> bool {
    exact_param(e, VARIABLE_ALIASES, VARIABLE_PARAMS)
}

fn exact_action_param(e: &str) -> bool {
    exact_param(e, ACTION_ALIASES, ACTION_PARAMS)
}

pub(crate) const VERBS: &[&str] = &[
    "add", "clear", "close", "copy", "enter", "exit", "find", "format", "get", "hide", "join", "lock", "move", "new", "open", "optimize", "pop",
    "push", "redo", "remove", "rename", "reset", "resize", "resume", "search", "select", "set", "show", "skip", "split", "step", "switch",
    "undo", "unlock", "watch", "connect", "disconnect", "read", "receive", "send", "write", "backup", "checkpoint", "compare", "compress",
    "convert", "convertfrom", "convertto", "dismount", "edit", "expand", "export", "group", "import", "initialize", "limit", "merge", "mount",
    "out", "publish", "restore", "save", "sync", "unpublish", "update", "debug", "measure", "ping", "repair", "resolve", "test", "trace",
    "approve", "assert", "build", "complete", "confirm", "deny", "deploy", "disable", "enable", "install", "invoke", "register", "request",
    "restart", "start", "stop", "submit", "suspend", "uninstall", "unregister", "wait", "block", "grant", "protect", "revoke", "unblock",
    "unprotect", "use", "sort", "tee", "where", "foreach",
];

fn names_variable(e: &str) -> bool {
    e.chars().count() >= 3 && ["-variable", "-sessionvariable", "-responseheadersvariable", "-statuscodevariable"].iter().any(|t| t.starts_with(e))
}

fn expression_text(e: &str) -> bool {
    e.contains(['$', '(', '@', '{', '['])
}

pub(crate) fn kde(e: &Element) -> bool {
    let types = e.element_types.as_deref().unwrap_or(&[]);
    for (i, kind) in types.iter().enumerate().skip(1) {
        let i = i - 1;
        let arg = e.args.get(i).map(String::as_str).unwrap_or("");
        if *kind != "StringConstant" && *kind != "Parameter" {
            if !expression_text(arg) {
                continue;
            }
            return true;
        }
        if *kind == "Parameter" {
            match e.children.as_ref().and_then(|c| c.get(i)).and_then(Option::as_ref) {
                Some(children) => {
                    if children.iter().any(|f| f.kind != "StringConstant") {
                        return true;
                    }
                }
                None => {
                    if let Some(o) = arg.find(':').filter(|o| *o > 0) {
                        if expression_text(&arg[o + 1..]) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq)]
enum Danger {
    None,
    Unreadable,
    GetModule,
    Ipconfig,
    DashOnly,
    Route,
}

struct Spec {
    safe_flags: Option<&'static [&'static str]>,
    allow_all: bool,
    danger: Danger,
}

const fn flags(safe: &'static [&'static str]) -> Spec {
    Spec { safe_flags: Some(safe), allow_all: false, danger: Danger::None }
}
const fn flags_unreadable(safe: &'static [&'static str]) -> Spec {
    Spec { safe_flags: Some(safe), allow_all: false, danger: Danger::Unreadable }
}
const ALL: Spec = Spec { safe_flags: None, allow_all: true, danger: Danger::None };
const ALL_UNREADABLE: Spec = Spec { safe_flags: None, allow_all: true, danger: Danger::Unreadable };
const NOTHING: Spec = Spec { safe_flags: None, allow_all: false, danger: Danger::None };

static TABLE: &[(&str, Spec)] = &[
    ("get-childitem", flags(&["-Path", "-LiteralPath", "-Filter", "-Include", "-Exclude", "-Recurse", "-Depth", "-Name", "-Force", "-Attributes", "-Directory", "-File", "-Hidden", "-ReadOnly", "-System"])),
    ("get-content", flags(&["-Path", "-LiteralPath", "-TotalCount", "-Head", "-Tail", "-Raw", "-Encoding", "-Delimiter", "-ReadCount"])),
    ("get-item", flags(&["-Path", "-LiteralPath", "-Force", "-Stream"])),
    ("get-itemproperty", flags(&["-Path", "-LiteralPath", "-Name"])),
    ("test-path", flags(&["-Path", "-LiteralPath", "-PathType", "-Filter", "-Include", "-Exclude", "-IsValid", "-NewerThan", "-OlderThan"])),
    ("resolve-path", flags(&["-Path", "-LiteralPath", "-Relative"])),
    ("get-filehash", flags(&["-Path", "-LiteralPath", "-Algorithm", "-InputStream"])),
    ("get-acl", flags(&["-Path", "-LiteralPath", "-Audit", "-Filter", "-Include", "-Exclude"])),
    ("set-location", flags(&["-Path", "-LiteralPath", "-PassThru", "-StackName"])),
    ("push-location", flags(&["-Path", "-LiteralPath", "-PassThru", "-StackName"])),
    ("pop-location", flags(&["-PassThru", "-StackName"])),
    ("select-string", flags(&["-Path", "-LiteralPath", "-Pattern", "-InputObject", "-SimpleMatch", "-CaseSensitive", "-Quiet", "-List", "-NotMatch", "-AllMatches", "-Encoding", "-Context", "-Raw", "-NoEmphasis"])),
    ("convertto-json", flags(&["-InputObject", "-Depth", "-Compress", "-EnumsAsStrings", "-AsArray"])),
    ("convertfrom-json", flags(&["-InputObject", "-Depth", "-AsHashtable", "-NoEnumerate"])),
    ("convertto-csv", flags(&["-InputObject", "-Delimiter", "-NoTypeInformation", "-NoHeader", "-UseQuotes"])),
    ("convertfrom-csv", flags(&["-InputObject", "-Delimiter", "-Header", "-UseCulture"])),
    ("convertto-xml", flags(&["-InputObject", "-Depth", "-As", "-NoTypeInformation"])),
    ("convertto-html", flags(&["-InputObject", "-Property", "-Head", "-Title", "-Body", "-Pre", "-Post", "-As", "-Fragment"])),
    ("format-hex", flags(&["-Path", "-LiteralPath", "-InputObject", "-Encoding", "-Count", "-Offset"])),
    ("get-member", flags(&["-InputObject", "-MemberType", "-Name", "-Static", "-View", "-Force"])),
    ("get-unique", flags(&["-InputObject", "-AsString", "-CaseInsensitive", "-OnType"])),
    ("compare-object", flags(&["-ReferenceObject", "-DifferenceObject", "-Property", "-SyncWindow", "-CaseSensitive", "-Culture", "-ExcludeDifferent", "-IncludeEqual", "-PassThru"])),
    ("join-string", flags(&["-InputObject", "-Property", "-Separator", "-SingleQuote", "-DoubleQuote", "-FormatString"])),
    ("get-random", flags(&["-InputObject", "-Minimum", "-Maximum", "-Count", "-SetSeed", "-Shuffle"])),
    ("convert-path", flags(&["-Path", "-LiteralPath"])),
    ("join-path", flags(&["-Path", "-ChildPath", "-AdditionalChildPath"])),
    ("split-path", flags(&["-Path", "-LiteralPath", "-Qualifier", "-NoQualifier", "-Parent", "-Leaf", "-LeafBase", "-Extension", "-IsAbsolute"])),
    ("get-itempropertyvalue", flags(&["-Path", "-LiteralPath", "-Name"])),
    ("get-psprovider", flags(&["-PSProvider"])),
    ("get-computerinfo", ALL),
    ("get-host", ALL),
    ("get-date", flags(&["-Date", "-Format", "-UFormat", "-DisplayHint", "-AsUTC"])),
    ("get-location", flags(&["-PSProvider", "-PSDrive", "-Stack", "-StackName"])),
    ("get-psdrive", flags(&["-Name", "-PSProvider", "-Scope"])),
    ("get-module", Spec { safe_flags: Some(&["-Name", "-ListAvailable", "-All", "-FullyQualifiedName", "-PSEdition"]), allow_all: false, danger: Danger::GetModule }),
    ("get-alias", flags(&["-Name", "-Definition", "-Scope", "-Exclude"])),
    ("get-history", flags(&["-Id", "-Count"])),
    ("get-culture", ALL),
    ("get-uiculture", ALL),
    ("get-timezone", flags(&["-Name", "-Id", "-ListAvailable"])),
    ("get-uptime", ALL),
    ("write-output", flags_unreadable(&["-InputObject", "-NoEnumerate"])),
    ("write-host", flags_unreadable(&["-Object", "-NoNewline", "-Separator", "-ForegroundColor", "-BackgroundColor"])),
    ("start-sleep", flags_unreadable(&["-Seconds", "-Milliseconds", "-Duration"])),
    ("format-table", ALL_UNREADABLE),
    ("format-list", ALL_UNREADABLE),
    ("format-wide", ALL_UNREADABLE),
    ("format-custom", ALL_UNREADABLE),
    ("measure-object", ALL_UNREADABLE),
    ("select-object", ALL_UNREADABLE),
    ("sort-object", ALL_UNREADABLE),
    ("group-object", ALL_UNREADABLE),
    ("where-object", ALL_UNREADABLE),
    ("out-string", ALL_UNREADABLE),
    ("out-host", ALL_UNREADABLE),
    ("get-netadapter", flags(&["-Name", "-InterfaceDescription", "-InterfaceIndex", "-Physical"])),
    ("get-netipaddress", flags(&["-InterfaceIndex", "-InterfaceAlias", "-AddressFamily", "-Type"])),
    ("get-netroute", flags(&["-InterfaceIndex", "-InterfaceAlias", "-AddressFamily", "-DestinationPrefix"])),
    ("get-dnsclient", flags(&["-InterfaceIndex", "-InterfaceAlias"])),
    ("get-winevent", flags(&["-LogName", "-ListLog", "-ListProvider", "-ProviderName", "-Path", "-MaxEvents", "-FilterXPath", "-Force", "-Oldest"])),
    ("git", NOTHING),
    ("gh", NOTHING),
    ("docker", NOTHING),
    ("ipconfig", Spec { safe_flags: Some(&["/all", "/allcompartments"]), allow_all: false, danger: Danger::Ipconfig }),
    ("netstat", flags(&["-a", "-b", "-e", "-f", "-n", "-o", "-p", "-q", "-r", "-s", "-t", "-x", "-y"])),
    ("systeminfo", flags(&["/FO", "/NH"])),
    ("tasklist", flags(&["/M", "/SVC", "/V", "/FI", "/FO", "/NH"])),
    ("where.exe", ALL),
    ("hostname", Spec { safe_flags: Some(&["-a", "-d", "-f", "-i", "-I", "-s", "-y", "-A"]), allow_all: false, danger: Danger::DashOnly }),
    ("whoami", flags(&["/user", "/groups", "/claims", "/priv", "/logonid", "/all", "/fo", "/nh"])),
    ("ver", ALL),
    ("arp", Spec { safe_flags: Some(&["-a", "-g", "-v", "-n"]), allow_all: false, danger: Danger::DashOnly }),
    ("route", Spec { safe_flags: Some(&["print", "PRINT", "-4", "-6"]), allow_all: false, danger: Danger::Route }),
    ("getmac", flags(&["/FO", "/NH", "/V"])),
    ("tree", flags(&["/F", "/A", "/Q", "/L"])),
    ("findstr", flags(&["/B", "/E", "/L", "/R", "/S", "/I", "/X", "/V", "/N", "/M", "/O", "/P", "/C", "/G", "/D", "/A"])),
    ("dotnet", NOTHING),
];

fn table(name: &str) -> Option<&'static Spec> {
    TABLE.iter().find(|(key, _)| *key == name).map(|(_, spec)| spec)
}

pub(crate) fn on_table(name: &str) -> bool {
    table(name).is_some()
}

const SINKS: &[&str] = &["out-null"];
const FORMATTERS: &[&str] = &["format-table", "format-list", "format-wide", "format-custom", "measure-object", "select-object", "sort-object", "group-object", "where-object", "out-string", "out-host"];
const SUB_CHECKED: &[&str] = &["git", "gh", "docker", "dotnet"];

pub(crate) fn tt(e: &str) -> String {
    canonical(e, Fold::LOWER)
}

fn fold(e: &str) -> String {
    Fold::current().apply(e)
}

pub(crate) fn sda(e: &Element) -> bool {
    let t = tt(&e.name);
    let mut parts = t.split('-');
    let (n, s) = (parts.next().unwrap_or(""), parts.next());
    e.name_type == "application" || (!SUB_CHECKED.contains(&t.as_str()) && (s.is_none() || !VERBS.contains(&n)))
}

fn pathext() -> Vec<String> {
    let mut out: Vec<String> = ["", ".exe", ".bat", ".cmd", ".com", ".ps1", ".vbs", ".js", ".wsf", ".vbe", ".jse", ".wsh", ".msc", ".cpl"].iter().map(|s| s.to_string()).collect();
    let env = crate::runtime_env::var("PATHEXT").unwrap_or_default();
    for s in env.split(';').take(64) {
        let a = s.trim().to_lowercase();
        if a.starts_with('.') && a.chars().count() <= 16 && !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

fn strip_pathext(e: &str) -> String {
    let lower = e.to_lowercase();
    for ext in pathext().iter().filter(|x| !x.is_empty()) {
        if lower.ends_with(ext.as_str()) {
            return e[..e.len() - ext.len()].to_string();
        }
    }
    e.to_string()
}

pub(crate) fn voe(n: &str) -> String {
    let mut e = n.len();
    loop {
        let o = n[..e].trim_end_matches(' ').len();
        let l = &n[..o];
        if l == "." || l == ".." {
            return l.to_string();
        }
        let r = n[..o].trim_end_matches('.').len();
        if r == e {
            return l.to_string();
        }
        e = r;
    }
}

fn before_colon(t: &str) -> &str {
    let n = t.rfind(['\n', '\r', '\u{2028}', '\u{2029}']).map(|i| i + t[i..].chars().next().map_or(1, char::len_utf8)).unwrap_or(0);
    match t[n..].find(':') {
        Some(e) => &t[..n + e],
        None => t,
    }
}

fn last_segment(e: &str, t: fn(&str) -> String) -> String {
    let s = t(e);
    let s = re(r"^[A-Za-z]:(?![\\/])", "").replace_all(&s, "");
    let mut a: Vec<String> = Vec::new();
    for i in s.split(['\\', '/']).filter(|p| !p.is_empty()) {
        let l = voe(before_colon(i));
        if l == "." || l.is_empty() {
            continue;
        }
        if l == ".." {
            if a.last().is_some_and(|x| x != "..") {
                a.pop();
            } else {
                a.push("..".into());
            }
            continue;
        }
        a.push(l);
    }
    a.last().cloned().unwrap_or_default().to_lowercase()
}

pub(crate) fn spellings(e: &str) -> Vec<(String, String)> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for t in [(|e: &str| e.to_string()) as fn(&str) -> String, q4, o_re, n_we] {
        let base = last_segment(e, t);
        if seen.contains(&base) {
            continue;
        }
        seen.push(base.clone());
        let stem = strip_pathext(&base);
        out.push((base, stem));
    }
    out
}

pub(crate) fn stems(e: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, stem) in spellings(e) {
        if !stem.is_empty() && !out.contains(&stem) {
            out.push(stem);
        }
    }
    out
}

fn shadowing_file(name: &str, cwd: &str) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let mut seen: Vec<String> = Vec::new();
    for (base, stem) in spellings(name) {
        let candidates = if base == stem { vec![stem] } else { vec![stem, base] };
        for i in candidates {
            if i.is_empty() || seen.contains(&i) {
                continue;
            }
            seen.push(i.clone());
            for ext in pathext() {
                let file = std::path::Path::new(cwd).join(format!("{i}{ext}"));
                if file.is_file() {
                    return Some(format!("{i}{ext}"));
                }
            }
        }
    }
    None
}

pub(crate) fn changes_directory(e: &str) -> bool {
    let t = e.to_lowercase();
    if ["cd..", "cd\\", "cd/", "cd~"].contains(&t.as_str()) || re(r"^[a-z]:$", "").is_match(&t) {
        return true;
    }
    let n = tt(e);
    matches!(n.as_str(), "set-location" | "push-location" | "pop-location" | "new-psdrive") || (cfg!(windows) && matches!(n.as_str(), "ndr" | "mount"))
}

pub(crate) fn is_sink(e: &str) -> bool {
    SINKS.contains(&tt(e).as_str())
}

pub(crate) fn safe_formatter(e: &Element, cwd: &str) -> bool {
    FORMATTERS.contains(&tt(&e.name).as_str()) && pct(e, cwd, false)
}

pub(crate) fn plain_pipeline(e: &Statement) -> bool {
    e.statement_type == "PipelineAst" && !e.commands.is_empty() && e.commands.iter().all(|t| t.element_type == "CommandAst")
}

fn entry(e: &str) -> Option<&'static Spec> {
    let n = fold(e);
    let s = if table(&n).is_some() { n } else { canonical(&n, Fold::current()) };
    if s == "convertfrom-csv" && crate::config::growthbook_safe_gate("bot_protected_tengu_enumerated_brooks", true) {
        return None;
    }
    table(&s)
}

pub(crate) fn wyl(e: &str) -> bool {
    let t = e.trim();
    if t.is_empty() {
        return false;
    }
    t.contains("$(")
        || re(r"(?:^|[^\w.])@\w+", "").is_match(t)
        || re(r"\.\w+\s*\(", "").is_match(t)
        || re(r"\$\w+\s*[+\-*/]?=", "").is_match(t)
        || t.contains("--%")
        || t.contains("\\\\")
        || re(r"(?<!:)//", "").is_match(t)
        || t.contains("::")
}

pub(crate) fn axn(e: &str, t: &Parsed, cwd: &str, ignore_convertible: bool) -> bool {
    if e.trim().is_empty() || !t.valid {
        return false;
    }
    let a = super::classify::sbe(t);
    if a.script_blocks || a.sub_expressions || a.expandable_strings || a.splatting || a.member_invocations || a.assignments || a.stop_parsing {
        return false;
    }
    let i = &t.statements;
    if i.is_empty() {
        return false;
    }
    if i.iter().map(|s| s.commands.len()).sum::<usize>() > 1 && i.iter().any(|o| o.commands.iter().any(|u| changes_directory(&u.name))) {
        return false;
    }
    for f in i {
        if f.commands.is_empty() {
            return false;
        }
        if f.redirections.iter().any(|c| !c.is_merging && !super::classify::is_null_target(&c.target)) {
            return false;
        }
        if !pct(&f.commands[0], cwd, ignore_convertible) {
            return false;
        }
        for c in &f.commands[1..] {
            if c.name_type == "application" {
                return false;
            }
            if is_sink(&c.name) && c.args.is_empty() {
                continue;
            }
            if !pct(c, cwd, ignore_convertible) {
                return false;
            }
        }
        if f.nested_commands.as_ref().is_some_and(|n| !n.is_empty()) {
            return false;
        }
    }
    true
}

fn squeeze(e: &str, exact: bool) -> String {
    if exact && e.chars().count() > 1 && e[1..].starts_with('-') {
        return e.to_string();
    }
    let mut out = String::new();
    for (i, c) in e.chars().enumerate() {
        if i > 0 && (c == '-' || c == '\'') {
            continue;
        }
        out.push(c);
    }
    out
}

fn first_is_dash(e: &str) -> bool {
    e.chars().next().is_some_and(is_dash)
}

fn not_printable(e: &str) -> bool {
    e.chars().any(|c| !(' '..='~').contains(&c))
}

pub(crate) fn ooo(e: &[String], t: Option<&[&str]>, full: bool) -> bool {
    let s = |x: &str| if full { action_param(x) } else { exact_action_param(x) };
    for (a, i) in e.iter().enumerate() {
        if !first_is_dash(i) {
            continue;
        }
        if t.and_then(|t| t.get(a + 1)).is_some_and(|k| *k != "Parameter") {
            continue;
        }
        let l = if i.starts_with('-') { i.clone() } else { format!("-{}", &i[i.chars().next().map_or(0, char::len_utf8)..]) };
        let f = l[1..].find(':').map(|x| x + 1);
        let o = match f { Some(f) => l[..f].to_lowercase(), None => l.to_lowercase() };
        let mut u: Option<String> = None;
        if !s(&o) && !s(&squeeze(&o, !full)) {
            let m = jp(&strip_line_continuations(&o)).to_lowercase();
            let p = m.get(1..).and_then(|r| r.find(':')).map(|x| x + 1);
            let h = match p { Some(p) => &m[..p], None => &m[..] };
            if !s(h) && !s(&squeeze(h, !full)) && !not_printable(&m) {
                continue;
            }
            if let Some(p) = p {
                let tail = &m[p + 1..];
                u = Some(if !tail.trim().is_empty() { tail.to_string() } else { e.get(a + 1).cloned().unwrap_or_default() });
            }
        }
        let c = f.map(|f| l[f + 1..].to_string());
        let value = u.unwrap_or_else(|| match &c {
            Some(c) if !c.trim().is_empty() => c.clone(),
            _ => e.get(a + 1).cloned().unwrap_or_default(),
        });
        let d = strip_one_quote(&value.to_lowercase()).trim().to_string();
        if !d.is_empty() && !ACTIONS.contains(&d.as_str()) {
            return true;
        }
    }
    false
}

fn strip_one_quote(e: &str) -> String {
    let mut out = e;
    if out.starts_with(['\'', '"']) {
        out = &out[1..];
    }
    if out.ends_with(['\'', '"']) {
        out = &out[..out.len() - 1];
    }
    out.to_string()
}

fn strip_line_continuations(e: &str) -> String {
    super::strip_continuations(e)
}

pub(crate) fn roo(e: &[String], t: Option<&[&str]>, full: bool) -> bool {
    let s = |x: &str| if full { variable_param(x) } else { exact_variable_param(x) };
    let a = |i: &str| s(i) || (full && (i.ends_with("variable") || names_variable(i)));
    for (i, l) in e.iter().enumerate() {
        if !first_is_dash(l) {
            continue;
        }
        if t.and_then(|t| t.get(i + 1)).is_some_and(|k| *k != "Parameter") {
            continue;
        }
        let f = if l.starts_with('-') { l.clone() } else { format!("-{}", &l[l.chars().next().map_or(0, char::len_utf8)..]) };
        let o = colon_value(&f);
        let u = match &o { Some(o) => f[..o.colon].to_lowercase(), None => f.to_lowercase() };
        if !a(&u) && !a(&squeeze(&u, !full)) {
            let h = jp(&strip_line_continuations(&u)).to_lowercase();
            if h != u && (a(&h) || a(&squeeze(&h, !full))) {
                return true;
            }
            if let Some(x) = h.get(1..).and_then(|r| r.find(':')).map(|x| x + 1) {
                if a(&squeeze(&h[..x], !full)) {
                    return true;
                }
            }
            if not_printable(&h) {
                return true;
            }
            continue;
        }
        let c = match &o {
            Some(o) => {
                if o.here_string || o.post.contains(['$', '`']) {
                    return true;
                }
                if o.resolved.is_empty() { e.get(i + 1).cloned().unwrap_or_default() } else { o.resolved.clone() }
            }
            None => e.get(i + 1).cloned().unwrap_or_default(),
        };
        if c.contains(['$', '`']) {
            return true;
        }
        let g = q4(be(&c)).to_lowercase().trim().to_string();
        if g.is_empty() {
            continue;
        }
        let d = g.strip_prefix('+').unwrap_or(&g);
        let mut p = d;
        if let Some(m) = d.rfind(':') {
            let h = &d[..m];
            if !SCOPES.contains(&h) && !re(r"^[0-9]+$", "").is_match(h) {
                return true;
            }
            p = &d[m + 1..];
        }
        if !re(r"^[a-z0-9_]+$", "").is_match(p) || PREFERENCES.contains(&p) {
            return true;
        }
    }
    false
}

fn splits(e: &str) -> bool {
    let trailing = e.len() - e.trim_end_matches('\\').len();
    e.contains('"') || (re(r"[\s\u0085\u180e]", "").is_match(e) && trailing % 2 == 1)
}

pub(crate) struct ColonValue {
    pub colon: usize,
    pub post: String,
    pub resolved: String,
    pub here_string: bool,
}

pub(crate) fn colon_value(e: &str) -> Option<ColonValue> {
    let first = e.chars().next()?;
    if !(is_dash(first) || first == '/') {
        return None;
    }
    let t = e[first.len_utf8()..].find(':').map(|x| x + first.len_utf8())?;
    let n = be(&e[t + 1..]).to_string();
    let s = be(&strip_line_continuations(&n)).to_string();
    let here = |x: &str| x.starts_with('@') && x[1..].chars().next().is_some_and(super::is_quote);
    Some(ColonValue { colon: t, here_string: here(&n) || here(&s), post: n, resolved: s })
}

pub(crate) fn may_reform(e: &str, t: bool) -> bool {
    let n = strip_line_continuations(e);
    if splits(e) || splits(&res(&n)) {
        return true;
    }
    if t {
        if let Some(s) = colon_value(e) {
            if s.here_string {
                return true;
            }
            let (a, i) = (&s.post, &s.resolved);
            let (l, f, o, u, c, g) = (q4(i), q4(a), o_re(i), o_re(a), n_we(i), n_we(a));
            if splits(&l) || splits(&f) || splits(&res(&l)) || splits(&o) || splits(&u) || splits(&res(&o)) || splits(&c) || splits(&g) || splits(&res(&c)) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn hazy_peach() -> bool {
    crate::config::growthbook_safe_gate("tengu_hazy_peach", true)
}

pub(crate) fn get_module_loads() -> bool {
    crate::config::growthbook_safe_gate("bot_protected_tengu_sienna_grebe", true)
}

pub(crate) fn wqe(e: &str, o: Option<&str>) -> bool {
    match o {
        Some(o) => o == "Parameter",
        None => first_is_dash(e),
    }
}

pub(crate) fn soo(e: &Element) -> bool {
    const SHADOWED: &[&str] = &["ac", "cat", "ci", "clear", "cp", "gsv", "help", "icim", "iwmi", "kill", "ls", "man", "md", "mkdir", "mv", "ogv", "ps", "rm", "rmdir", "sleep", "start", "tee", "write"];
    !tt(&e.name).contains('-') || e.name_type == "application" || (!cfg!(windows) && SHADOWED.contains(&e.name.to_lowercase().as_str()))
}

pub(crate) fn k2o(e: &str) -> bool {
    e.chars().next().is_some_and(|t| t != '-' && is_dash(t))
}

fn types(e: &Element) -> Option<Vec<&'static str>> {
    e.element_types.clone()
}

pub(crate) fn pct(e: &Element, cwd: &str, ignore_convertible: bool) -> bool {
    if e.name_type == "application" {
        let first = if hazy_peach() { e.text.split(['\t', '\n', '\u{b}', '\u{c}', '\r', ' ']).next() } else { e.text.split(char::is_whitespace).next() };
        if fold(first.unwrap_or("")) != "where.exe" {
            return false;
        }
    }
    let Some(s) = entry(&e.name) else { return false };
    let dangerous = match s.danger {
        Danger::None => false,
        Danger::Unreadable => kde(e),
        Danger::GetModule => get_module_loads() || e.name.to_lowercase() != "get-module",
        Danger::Ipconfig => e.args.iter().any(|n| !n.starts_with('/') && !n.starts_with('-')),
        Danger::DashOnly => e.args.iter().any(|n| !n.starts_with('-')),
        Danger::Route => e.args.iter().find(|s| !s.starts_with('-')).map(|s| s.to_lowercase()).as_deref() != Some("print"),
    };
    if dangerous {
        return false;
    }
    let Some(et) = types(e) else { return false };
    for o in 1..et.len() {
        let u = et[o];
        let arg = e.args.get(o - 1).map(String::as_str).unwrap_or("");
        if u != "StringConstant" && u != "Parameter" {
            if !expression_text(arg) {
                continue;
            }
            return false;
        }
        if u == "Parameter" {
            match e.children.as_ref().and_then(|c| c.get(o - 1)).and_then(Option::as_ref) {
                Some(c) => {
                    if c.iter().any(|g| g.kind != "StringConstant") {
                        return false;
                    }
                }
                None => {
                    if let Some(d) = arg.find(':').filter(|d| *d > 0) {
                        if expression_text(&arg[d + 1..]) {
                            return false;
                        }
                    }
                }
            }
        }
    }
    let a = tt(&e.name);
    let i = SUB_CHECKED.contains(&a.as_str());
    let l = a.contains('-');
    if !ignore_convertible {
        if let Some(typed) = &e.typed_args {
            if soo(e) && (typed.iter().any(|x| k2o(x)) || !pct(&Element { args: typed.clone(), typed_args: None, ..e.clone() }, cwd, ignore_convertible)) {
                return false;
            }
        }
    }
    let f = e.name_type != "cmdlet";
    if cfg!(windows) {
        if !ignore_convertible && sda(e) && (e.dash_folded || e.args.iter().any(|o| o.chars().any(|c| ('\u{80}'..='\u{ffff}').contains(&c)))) {
            return false;
        }
        if (f || i) && e.args.iter().any(|o| may_reform(o, !l || e.name_type == "application")) {
            return false;
        }
        if shadowing_file(&e.name, cwd).is_some() {
            return false;
        }
    }
    if !l || e.name_type == "application" {
        for o in 1..et.len() {
            let u = et[o];
            if u != "StringConstant" && u != "Parameter" {
                return false;
            }
            let arg = e.args.get(o - 1);
            if arg.is_some_and(|x| ejr(x)) {
                return false;
            }
            if u == "Parameter" && !i && arg.is_some_and(|x| x.contains(':')) {
                return false;
            }
        }
    }
    if i {
        let mut o: Option<Vec<String>> = None;
        for u in 1..et.len() {
            let c = e.args.get(u - 1).cloned().unwrap_or_default();
            if et[u] == "Parameter" {
                if let Some(g) = colon_value(&c) {
                    if g.here_string {
                        return false;
                    }
                    let list = o.get_or_insert_with(|| e.args[..u - 1].to_vec());
                    let d = jp(&q4(&g.resolved));
                    if ejr(&d) {
                        return false;
                    }
                    list.push(c[..g.colon].to_string());
                    list.push(d);
                    continue;
                }
            }
            if let Some(list) = o.as_mut() {
                list.push(c);
            }
        }
        if let Some(o) = o {
            if !sub_check(&a, &o) {
                return false;
            }
        }
        return sub_check(&a, &e.args);
    }
    if l && ooo(&e.args, Some(&et[..]), true) {
        return false;
    }
    if l && roo(&e.args, Some(&et[..]), true) {
        return false;
    }
    if s.allow_all {
        return true;
    }
    let is_flag = |u: &String, c: usize| if l { wqe(u, et.get(c + 1).copied()) } else { u.starts_with('-') };
    let safe = match s.safe_flags {
        Some(safe) if !safe.is_empty() => safe,
        _ => return !e.args.iter().enumerate().any(|(c, u)| is_flag(u, c)),
    };
    for (o, u) in e.args.iter().enumerate() {
        if !is_flag(u, o) {
            continue;
        }
        let mut g = if l { format!("-{}", &u[u.chars().next().map_or(0, char::len_utf8)..]) } else { u.clone() };
        if l || u.starts_with('/') {
            if let Some(p) = g.find(':').filter(|p| *p > 0) {
                g.truncate(p);
            }
        }
        let d = g.to_lowercase();
        if l && is_common(&d) {
            continue;
        }
        if !(if l { safe.iter().any(|p| p.to_lowercase() == d) } else { safe.contains(&g.as_str()) }) {
            return false;
        }
    }
    true
}

fn sub_check(e: &str, t: &[String]) -> bool {
    if t.iter().any(|x| k2o(x)) {
        return false;
    }
    match e {
        "git" => git(t),
        "gh" => false,
        "docker" => docker(t),
        "dotnet" => dotnet(t),
        _ => false,
    }
}

const GIT_REFUSED: &[&str] = &["-c", "-C", "--exec-path", "--config-env", "--git-dir", "--work-tree", "--bare", "--attr-source", "--help", "-h", "--shallow-file"];
const GIT_VALUED: &[&str] = &["-c", "-C", "--exec-path", "--config-env", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--shallow-file"];

fn git_valued(e: &str) -> bool {
    !e.contains('=') && GIT_VALUED.contains(&e)
}

fn same_words(e: &[String], t: &[String]) -> bool {
    use crate::bash_ast::readonly::flag_like;
    for (s, a) in e.iter().zip(t) {
        if a.contains('\0') || wcd(s).contains('\0') {
            return false;
        }
        if flag_like(a) != flag_like(s) || (a == "--") != (s == "--") {
            return false;
        }
        if flag_like(s) && s != a && git_valued(s) != git_valued(a) {
            return false;
        }
    }
    true
}

fn resolved(e: &[String]) -> Vec<String> {
    e.iter().map(|t| super::parse::ybe(&jp(&strip_line_continuations(t)))).collect()
}

fn git(e: &[String]) -> bool {
    let t = resolved(e);
    same_words(e, &t) && git_words(e) && git_words(&t)
}

fn git_words(e: &[String]) -> bool {
    if e.is_empty() {
        return true;
    }
    if cfg!(windows) && e.iter().any(|c| may_reform(c, true)) {
        return false;
    }
    if e.iter().any(|c| c.contains('$')) {
        return false;
    }
    let mut t = 0;
    while t < e.len() {
        let c = &e[t];
        if c.is_empty() || !c.starts_with('-') {
            break;
        }
        for m in ["-c", "-C"] {
            if c.len() > m.len() && c.starts_with(m) && (m == "-C" || !c[m.len()..].starts_with('-')) {
                return false;
            }
        }
        let g = c.contains('=');
        let d = if g { c.split('=').next().unwrap_or("") } else { c.as_str() };
        if GIT_REFUSED.contains(&d) {
            return false;
        }
        t += if !g && GIT_VALUED.contains(&d) { 2 } else { 1 };
    }
    if t >= e.len() {
        return true;
    }
    let s = fold(&e[t]);
    let a = if t + 1 < e.len() { fold(&e[t + 1]) } else { String::new() };
    let (spec, words) = match crate::bash_ast::readonly_table::TABLE.iter().find(|(key, _)| *key == format!("git {s} {a}")) {
        Some((key, spec)) => ((*key, spec), 2),
        None => match crate::bash_ast::readonly_table::TABLE.iter().find(|(key, _)| *key == format!("git {s}")) {
            Some((key, spec)) => ((*key, spec), 1),
            None => return false,
        },
    };
    if s.contains(' ') {
        return false;
    }
    let u: Vec<String> = e[(t + words).min(e.len())..].to_vec();
    if s == "ls-remote" {
        let mut c = false;
        for g in &u {
            if !c && g == "--" {
                c = true;
                continue;
            }
            if c || g == "-" || !g.starts_with('-') {
                return false;
            }
        }
    }
    if spec.1.callback && crate::bash_ast::readonly::callback_dangerous(spec.0, &u, "") {
        return false;
    }
    crate::bash_ast::readonly::flags_ok(&u, 0, spec.1, "git")
}

const DOCKER_REFUSED: &[&str] = &["-H", "-c", "-r", "--host", "--context", "--config", "--tlscacert", "--tlscert", "--tlskey", "--url", "--connection", "--identity", "--remote", "--module", "--out"];

fn docker(e: &[String]) -> bool {
    if e.is_empty() {
        return true;
    }
    let t = resolved(e);
    if e.iter().any(|l| super::parse::ybe(l) != *l) {
        return false;
    }
    if cfg!(windows) && e.iter().any(|l| may_reform(l, true)) {
        return false;
    }
    if t.iter().any(|l| l.contains('$')) {
        return false;
    }
    let short: Vec<char> = DOCKER_REFUSED.iter().filter(|x| x.len() == 2 && !x.starts_with("--")).filter_map(|x| x.chars().nth(1)).collect();
    let long: Vec<&str> = DOCKER_REFUSED.iter().copied().filter(|x| x.starts_with("--")).chain(["--tls"]).collect();
    for l in &t {
        if l.starts_with('-') && !l[1..].starts_with('-') {
            for u in l.chars().skip(1) {
                if short.contains(&u) || (u != 'h' && u.to_lowercase().next().is_some_and(|x| short.contains(&x))) {
                    return false;
                }
            }
        }
        let f = l.to_lowercase();
        if long.iter().any(|o| f.starts_with(o)) {
            return false;
        }
    }
    let s = format!("docker {}", fold(t.first().map(String::as_str).unwrap_or("")));
    if s == "docker ps" || s == "docker images" {
        return true;
    }
    let Some((key, spec)) = crate::bash_ast::readonly_table::TABLE.iter().find(|(key, _)| *key == s) else { return false };
    let i: Vec<String> = t[1..].to_vec();
    if spec.callback && crate::bash_ast::readonly::callback_dangerous(key, &i, "") {
        return false;
    }
    crate::bash_ast::readonly::flags_ok(&i, 0, spec, "docker")
}

fn dotnet(e: &[String]) -> bool {
    !e.is_empty() && e.iter().all(|n| matches!(fold(n).as_str(), "--list-runtimes" | "--list-sdks"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(name: &str, args: &[(&str, &'static str)]) -> Element {
        let mut types = vec!["StringConstant"];
        types.extend(args.iter().map(|(_, t)| *t));
        Element {
            name: name.into(),
            name_type: super::super::parse::name_type(name),
            element_type: "CommandAst",
            args: args.iter().map(|(a, _)| a.to_string()).collect(),
            text: std::iter::once(name).chain(args.iter().map(|(a, _)| *a)).collect::<Vec<_>>().join(" "),
            element_types: Some(types),
            ..Element::default()
        }
    }

    #[test]
    fn the_read_only_table_allows_safe_flags_only() {
        assert!(pct(&cmd("Get-ChildItem", &[("-Recurse", "Parameter"), ("src", "StringConstant")]), "/tmp", false));
        assert!(pct(&cmd("gci", &[("-Force", "Parameter")]), "/tmp", false), "an alias reads as its cmdlet");
        assert!(pct(&cmd("Get-ChildItem", &[("-Include", "Parameter"), ("x", "StringConstant"), ("-OutVariable", "Parameter"), ("v", "StringConstant")]), "/tmp", false), "a common parameter writing a plain variable");
        assert!(!pct(&cmd("Get-ChildItem", &[("-Include", "Parameter"), ("x", "StringConstant"), ("-OutVariable", "Parameter"), ("ErrorActionPreference", "StringConstant")]), "/tmp", false), "a common parameter writing a preference variable");
        assert!(!pct(&cmd("Get-Content", &[("-Wait", "Parameter")]), "/tmp", false), "a flag not on the table");
        assert!(!pct(&cmd("Get-Content", &[("$env:X", "Variable")]), "/tmp", false), "an argument the parse cannot read");
        assert!(pct(&cmd("Get-Content", &[("-ErrorAction", "Parameter"), ("SilentlyContinue", "StringConstant")]), "/tmp", false));
        assert!(!pct(&cmd("Get-Content", &[("-ErrorAction", "Parameter"), ("Inquire", "StringConstant")]), "/tmp", false));
        assert!(!pct(&cmd("Remove-Item", &[("x", "StringConstant")]), "/tmp", false));
    }

    #[test]
    fn git_and_dotnet_are_checked_by_their_own_tables() {
        assert!(pct(&cmd("git", &[("status", "StringConstant")]), "/tmp", false));
        assert!(pct(&cmd("git", &[("log", "StringConstant"), ("--oneline", "Parameter")]), "/tmp", false));
        assert!(!pct(&cmd("git", &[("-c", "Parameter"), ("core.pager=x", "StringConstant"), ("log", "StringConstant")]), "/tmp", false));
        assert!(!pct(&cmd("git", &[("push", "StringConstant")]), "/tmp", false));
        assert!(pct(&cmd("dotnet", &[("--list-sdks", "Parameter")]), "/tmp", false));
        assert!(!pct(&cmd("dotnet", &[("build", "StringConstant")]), "/tmp", false));
        assert!(!pct(&cmd("gh", &[("pr", "StringConstant"), ("list", "StringConstant")]), "/tmp", false));
    }

    #[test]
    fn preference_and_variable_parameters_are_read_as_powershell_binds_them() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(ooo(&args(&["-ea", "Inquire"]), None, true));
        assert!(!ooo(&args(&["-ErrorA:Stop"]), None, true));
        assert!(roo(&args(&["-OutVariable", "PSDefaultParameterValues"]), None, true));
        assert!(!roo(&args(&["-OutVariable", "global:found"]), None, true));
        assert!(roo(&args(&["-ov", "$x"]), None, true));
        assert_eq!(voe("name. . "), "name");
        assert_eq!(voe(".."), "..");
    }
}
