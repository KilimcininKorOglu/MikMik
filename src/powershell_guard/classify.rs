use serde_json::{json, Value};

use super::parse::{self, Element, Parsed, Redirection, Statement, MODULE_LOAD_WHILE_PARSING};
use super::readonly::{self as ro, tt, wqe};
use super::rules::{self, Fold, Mode};
use super::{be, ejr, is_dash, jp, lda, n_we, o_re, q4, strip_continuations};
use crate::bash_ast::jsre::re;
use crate::bash_ast::perm::{self, Env};

pub(crate) const TOOL: &str = "PowerShell";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Behavior {
    Allow,
    Ask,
    Deny,
    Passthrough,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RuleRef {
    pub content: String,
    pub behavior: &'static str,
    pub source: &'static str,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Why {
    Rule(RuleRef),
    Other { reason: String, stands_for_deny_rules: bool, miss: Option<&'static str> },
    Safety { reason: String, approvable: bool, breaker: Option<&'static str>, also: Vec<&'static str> },
    Sub(Vec<(String, Decision)>),
    Mode(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Decision {
    pub behavior: Behavior,
    pub message: String,
    pub why: Option<Why>,
    pub suggestions: Option<Vec<Value>>,
    pub blocked_path: Option<String>,
    pub matched_ask_rule: Option<RuleRef>,
    pub suppress_always_allow: bool,
    pub rule_proof: bool,
}

impl Decision {
    pub(crate) fn new(behavior: Behavior, message: impl Into<String>, why: Option<Why>) -> Decision {
        Decision { behavior, message: message.into(), why, suggestions: None, blocked_path: None, matched_ask_rule: None, suppress_always_allow: false, rule_proof: false }
    }
    pub(crate) fn ask(message: impl Into<String>) -> Decision {
        Decision::new(Behavior::Ask, message, None)
    }
    pub(crate) fn pass_message(message: &str) -> Decision {
        Decision::new(Behavior::Passthrough, message, None)
    }
    pub(crate) fn other(behavior: Behavior, reason: impl Into<String>) -> Decision {
        let reason = reason.into();
        Decision::new(behavior, reason.clone(), Some(Why::Other { reason, stands_for_deny_rules: false, miss: None }))
    }
    pub(crate) fn safety_ask(reason: String) -> Decision {
        Decision::new(Behavior::Ask, reason.clone(), Some(Why::Safety { reason, approvable: false, breaker: Some("outsideReadsBlocked"), also: vec![] }))
    }
    fn denies(reason: String) -> Decision {
        Decision::new(Behavior::Deny, reason.clone(), Some(Why::Other { reason, stands_for_deny_rules: true, miss: None }))
    }
    fn rule(behavior: Behavior, message: impl Into<String>, rule: &RuleRef) -> Decision {
        Decision::new(behavior, message, Some(Why::Rule(rule.clone())))
    }
    pub(crate) fn with_suggestions(mut self, s: Vec<Value>) -> Decision {
        self.suggestions = Some(s);
        self
    }
    fn wrapped(self, command: &str) -> Decision {
        let inner = self.clone();
        Decision { why: Some(Why::Sub(vec![(command.to_string(), inner)])), ..self }
    }
    pub(crate) fn outside_reads(&self) -> bool {
        matches!(&self.why, Some(Why::Safety { breaker: Some("outsideReadsBlocked"), .. }))
    }
}

fn jl(why: &Option<Why>) -> bool {
    matches!(why, Some(Why::Safety { breaker: Some("outsideReadsBlocked"), .. }))
}

fn not_granted() -> String {
    format!("Claude requested permissions to use {TOOL}, but you haven't granted it yet.")
}

fn rule_message(rule: &RuleRef) -> String {
    format!("Permission rule '{TOOL}({})' from {} requires approval for this {TOOL} command", rule.content, crate::permissions::source_display(rule.source))
}

fn computed(e: &str) -> Decision {
    let o = format!("{e} names a path that is computed at run time, which cannot be checked against the read block (permissions.blockReadsOutsideWorkingDirectories)");
    Decision::safety_ask(o)
}

fn unanalyzable(e: &str) -> Decision {
    let o = format!("{}; under the read block (permissions.blockReadsOutsideWorkingDirectories) a command the shell parser cannot analyze asks the person", e.strip_suffix('.').unwrap_or(e));
    Decision::safety_ask(o).with_suggestions(vec![])
}

pub(crate) struct Ctx<'a> {
    pub env: &'a Env<'a>,
    pub deny: Vec<RuleRef>,
    pub ask: Vec<RuleRef>,
    pub allow: Vec<RuleRef>,
    pub content_deny_rules: bool,
    pub mode: &'static str,
    pub block_reads: bool,
    pub clamped: bool,
    pub offer_accept_edits: bool,
    pub untrusted_checkout: Option<String>,
    pub bare_repo: Option<&'static str>,
    pub root: String,
    pub dirs: Vec<String>,
}

#[derive(Default)]
pub(crate) struct Flags {
    pub sub_expressions: bool,
    pub script_blocks: bool,
    pub splatting: bool,
    pub expandable_strings: bool,
    pub member_invocations: bool,
    pub assignments: bool,
    pub stop_parsing: bool,
}

pub(crate) fn sbe(e: &Parsed) -> Flags {
    let mut o = Flags { stop_parsing: e.has_stop_parsing, ..Flags::default() };
    let mut see = |h: &Element| {
        for g in h.element_types.iter().flatten() {
            match *g {
                "ScriptBlock" => o.script_blocks = true,
                "SubExpression" => o.sub_expressions = true,
                "ExpandableString" => o.expandable_strings = true,
                "MemberInvocation" => o.member_invocations = true,
                _ => {}
            }
        }
    };
    let mut assignments = false;
    let mut patterns = Vec::new();
    for h in &e.statements {
        if h.statement_type == "AssignmentStatementAst" {
            assignments = true;
        }
        h.commands.iter().for_each(&mut see);
        h.nested_commands.iter().flatten().for_each(&mut see);
        if let Some(p) = &h.security_patterns {
            patterns.push(p.clone());
        }
    }
    o.assignments = assignments;
    for p in patterns {
        o.member_invocations |= p.has_member_invocations;
        o.sub_expressions |= p.has_sub_expressions;
        o.expandable_strings |= p.has_expandable_strings;
        o.script_blocks |= p.has_script_blocks;
    }
    o.splatting = e.variables.iter().any(|h| h.is_splatted);
    o
}

fn q5(e: &Parsed) -> Vec<&Element> {
    e.statements.iter().flat_map(|s| s.commands.iter().chain(s.nested_commands.iter().flatten())).collect()
}

pub(crate) fn is_null_target(e: &str) -> bool {
    let o = e.trim().to_lowercase();
    o == "$null" || o == "${null}"
}

fn all_redirections(e: &Parsed) -> Vec<&Redirection> {
    let mut o = Vec::new();
    for s in &e.statements {
        o.extend(s.redirections.iter());
        for h in s.nested_commands.iter().flatten() {
            o.extend(h.redirections.iter().flatten());
        }
    }
    o
}

fn file_redirections(e: &Parsed) -> Vec<&Redirection> {
    all_redirections(e).into_iter().filter(|o| !o.is_merging && !is_null_target(&o.target)).collect()
}

fn alias_of(e: &str) -> Option<String> {
    rules::ALIASES.iter().find(|(a, _)| *a == e).map(|(_, c)| c.to_lowercase())
}

fn runs(e: &Parsed, o: &str) -> bool {
    let s = o.to_lowercase();
    let h = alias_of(&s);
    for s_ in &e.statements {
        for c in s_.commands.iter().chain(s_.nested_commands.iter().flatten()) {
            let g = c.name.to_lowercase();
            if g == s {
                return true;
            }
            let y = alias_of(&g);
            if y.as_deref() == Some(s.as_str()) || h.as_deref() == Some(g.as_str()) || (y.is_some() && y == h) {
                return true;
            }
        }
    }
    false
}

fn names_param(args: &[String], o: &str, s: &str) -> bool {
    let (h, g) = (o.to_lowercase(), s.to_lowercase());
    args.iter().any(|y| {
        let r = y.get(1..).and_then(|t| t.find(':')).map(|r| r + 1);
        let head = match r { Some(r) => &y[..r], None => y };
        let i = strip_continuations(head).replace('`', "").to_lowercase();
        i.starts_with(&g) && h.starts_with(&i) && i.len() <= h.len()
    })
}

fn has_param(e: &Element, o: &str, s: &str) -> bool {
    if names_param(&e.args, o, s) {
        return true;
    }
    let args: Vec<String> = e.args.iter().map(|m| match m.chars().next() { Some(c) if c == '/' || (c != '-' && is_dash(c)) => format!("-{}", &m[c.len_utf8()..]), _ => m.clone() }).collect();
    names_param(&args, o, s)
}

fn is_powershell(e: &str) -> bool {
    let s = e.to_lowercase();
    let names = ["pwsh", "pwsh.exe", "powershell", "powershell.exe"];
    if names.contains(&s.as_str()) {
        return true;
    }
    s.rfind(['/', '\\']).is_some_and(|o| names.contains(&&s[o + 1..]))
}

const CLM_TYPES: &[&str] = &[
    "alias", "allowemptycollection", "allowemptystring", "allownull", "argumentcompleter", "argumentcompletions", "array", "bigint", "bool", "byte", "char", "cimclass", "cimconverter", "ciminstance", "cimtype", "cmdletbinding", "cultureinfo", "datetime", "decimal", "double", "dsclocalconfigurationmanager", "dscproperty", "dscresource", "experimentaction", "experimental", "experimentalfeature", "float", "guid", "hashtable", "int", "int16", "int32", "int64", "ipaddress", "ipendpoint", "long", "mailaddress", "norunspaceaffinity", "nullstring", "objectsecurity", "ordered", "outputtype", "parameter", "physicaladdress", "pscredential", "pscustomobject", "psdefaultvalue", "pslistmodifier", "psobject", "psprimitivedictionary", "pstypenameattribute", "ref", "regex", "sbyte", "securestring", "semver", "short", "single", "string", "supportswildcards", "switch", "timespan", "uint", "uint16", "uint32", "uint64", "ulong", "uri", "ushort", "validatecount", "validatedrive", "validatelength", "validatenotnull", "validatenotnullorempty", "validatenotnullorwhitespace", "validatepattern", "validaterange", "validatescript", "validateset", "validatetrusteddata", "validateuserdrive", "version", "void", "wildcardpattern", "x500distinguishedname", "x509certificate", "xml",
    "system.array", "system.boolean", "system.byte", "system.char", "system.datetime", "system.decimal", "system.double", "system.guid", "system.int16", "system.int32", "system.int64", "system.numerics.biginteger", "system.sbyte", "system.single", "system.string", "system.timespan", "system.uint16", "system.uint32", "system.uint64", "system.uri", "system.version", "system.void", "system.collections.hashtable", "system.text.regularexpressions.regex", "system.globalization.cultureinfo", "system.net.ipaddress", "system.net.ipendpoint", "system.net.mail.mailaddress", "system.net.networkinformation.physicaladdress", "system.security.securestring", "system.security.cryptography.x509certificates.x509certificate", "system.security.cryptography.x509certificates.x500distinguishedname", "system.xml.xmldocument", "system.management.automation.pscredential", "system.management.automation.pscustomobject", "system.management.automation.pslistmodifier", "system.management.automation.psobject", "system.management.automation.psprimitivedictionary", "system.management.automation.psreference", "system.management.automation.semanticversion", "system.management.automation.switchparameter", "system.management.automation.wildcardpattern", "system.management.automation.language.nullstring", "microsoft.management.infrastructure.cimclass", "microsoft.management.infrastructure.cimconverter", "microsoft.management.infrastructure.ciminstance", "microsoft.management.infrastructure.cimtype", "system.collections.specialized.ordereddictionary", "system.security.accesscontrol.objectsecurity", "object", "system.object", "microsoft.powershell.commands.modulespecification",
];

fn clm_type(e: &str) -> bool {
    let o = e.to_lowercase();
    let o = o.strip_suffix("[]").unwrap_or(&o).to_string();
    let o = re(r"\[.*\]$", "").replace_all(&o, "");
    CLM_TYPES.contains(&o.trim())
}

const GET_MODULE_MESSAGE: &str = "This command may run Get-Module, which can load a module manifest, and a manifest can run any command. Approve only if you trust every module or path it names or receives from the pipeline";

const SCRIPT_RUNNERS: &[&str] = &["invoke-command", "start-job", "start-threadjob", "register-scheduledjob"];
const BLOCK_RUNNERS: &[&str] = &["invoke-command", "icm", "invoke-expression", "iex", "start-job", "sajb", "start-threadjob", "register-scheduledjob", "register-engineevent", "register-objectevent", "register-wmievent", "new-pssession", "nsn", "enter-pssession", "etsn", "foreach-object", "%", "add-type"];
const MODULE_LOADERS: &[&str] = &["import-module", "ipmo", "install-module", "save-module", "update-module", "install-script", "save-script", "install-psresource", "save-psresource", "update-psresource", "find-module", "find-script", "install-package", "import-psresource", "using"];

struct SnAsk {
    message: String,
    rule_proof: bool,
}

fn sn_ask(message: impl Into<String>) -> Option<SnAsk> {
    Some(SnAsk { message: message.into(), rule_proof: false })
}

fn security(e: &Parsed) -> Option<SnAsk> {
    if !e.valid {
        return sn_ask("Could not parse command for security analysis");
    }
    let all = q5(e);
    let flags = sbe(e);
    if runs(e, "Invoke-Expression") {
        return sn_ask("Command uses Invoke-Expression which can execute arbitrary code");
    }
    for s in &all {
        if s.element_type == "CommandAst" && s.element_types.as_ref().and_then(|t| t.first()).is_some_and(|o| *o != "StringConstant") {
            return sn_ask("Command name is a dynamic expression which cannot be statically validated");
        }
    }
    if all.iter().any(|s| is_powershell(&s.name) && has_param(s, "-encodedcommand", "-e")) {
        return sn_ask("Command uses encoded parameters which obscure intent");
    }
    if all.iter().any(|s| is_powershell(&s.name)) {
        return sn_ask("Command spawns a nested PowerShell process which cannot be validated");
    }
    let downloads = |n: &str| matches!(n.to_lowercase().as_str(), "invoke-webrequest" | "iwr" | "invoke-restmethod" | "irm" | "new-object" | "start-bitstransfer");
    let executes = |n: &str| matches!(n.to_lowercase().as_str(), "invoke-expression" | "iex");
    for o in &e.statements {
        if o.commands.len() >= 2 && o.commands.iter().any(|b| downloads(&b.name)) && o.commands.iter().any(|b| executes(&b.name)) {
            return sn_ask("Command downloads and executes remote code");
        }
    }
    if all.iter().any(|o| downloads(&o.name)) && all.iter().any(|o| executes(&o.name)) {
        return sn_ask("Command downloads and executes remote code");
    }
    for s in &all {
        let o = s.name.to_lowercase();
        if o == "start-bitstransfer" {
            return sn_ask("Command downloads files via BITS transfer");
        }
        if (o == "certutil" || o == "certutil.exe") && s.args.iter().any(|m| matches!(m.to_lowercase().as_str(), "-urlcache" | "/urlcache")) {
            return sn_ask("Command uses certutil to download from a URL");
        }
        if (o == "bitsadmin" || o == "bitsadmin.exe") && s.args.iter().any(|c| c.to_lowercase() == "/transfer") {
            return sn_ask("Command downloads files via BITS transfer");
        }
    }
    if runs(e, "Add-Type") {
        return sn_ask("Command compiles and loads .NET code");
    }
    for s in &all {
        if s.name.to_lowercase() != "new-object" {
            continue;
        }
        if has_param(s, "-comobject", "-com") {
            return sn_ask("Command instantiates a COM object which may have execution capabilities");
        }
        let mut o: Option<String> = None;
        for (c, m) in s.args.iter().enumerate() {
            let h = m.to_lowercase();
            if h.starts_with("-t") && h.contains(':') {
                let b = m.find(':').unwrap_or(0);
                if "-typename".starts_with(&h[..b]) {
                    o = Some(m[b + 1..].to_string());
                    break;
                }
            }
            if h.starts_with("-t") && "-typename".starts_with(&h) && c + 1 < s.args.len() {
                o = Some(s.args[c + 1].clone());
                break;
            }
        }
        if o.is_none() {
            let mut h = 0;
            while h < s.args.len() {
                let b = &s.args[h];
                if b.starts_with('-') {
                    let y = b.to_lowercase();
                    if y.starts_with("-t") && "-typename".starts_with(&y) {
                        h += 2;
                        continue;
                    }
                    if let Some(g) = b.find(':') {
                        if be(&b[g + 1..]).is_empty() && crate::config::growthbook_safe_gate("tengu_prancy_lantern", true) {
                            return sn_ask(format!("New-Object argument '{b}' has nothing after its colon, so Claude Code cannot tell which .NET type this command would create"));
                        }
                        h += 1;
                        continue;
                    }
                    if y == "-strict" {
                        h += 1;
                        continue;
                    }
                    if ["-argumentlist", "-comobject", "-property"].contains(&y.as_str()) {
                        h += 2;
                        continue;
                    }
                    h += 1;
                    continue;
                }
                o = Some(b.clone());
                break;
            }
        }
        if let Some(o) = o.filter(|o| !clm_type(o)) {
            return sn_ask(format!("New-Object instantiates .NET type '{o}' outside the ConstrainedLanguage allowlist"));
        }
    }
    for s in &all {
        let o = s.name.to_lowercase();
        let c = alias_of(&o).unwrap_or(o);
        if !SCRIPT_RUNNERS.contains(&c.as_str()) {
            continue;
        }
        if has_param(s, "-filepath", "-f") || has_param(s, "-literalpath", "-l") {
            return sn_ask(format!("{} -FilePath executes an arbitrary script file", s.name));
        }
        for (m, b) in s.args.iter().enumerate() {
            if s.element_types.as_ref().and_then(|t| t.get(m + 1)) == Some(&"StringConstant") && !b.is_empty() && !b.starts_with('-') {
                return sn_ask(format!("{} with positional string argument binds to -FilePath and executes a script file", s.name));
            }
        }
    }
    if all.iter().any(|s| matches!(s.name.to_lowercase().as_str(), "invoke-item" | "ii")) {
        return sn_ask("Invoke-Item opens files with the default handler (ShellExecute). On executable files this runs arbitrary code.");
    }
    for s in &all {
        let o = s.name.to_lowercase();
        if ["register-scheduledtask", "new-scheduledtask", "new-scheduledtaskaction", "set-scheduledtask"].contains(&o.as_str()) {
            return sn_ask(format!("{} creates or modifies a scheduled task (persistence primitive)", s.name));
        }
        if (o == "schtasks" || o == "schtasks.exe") && s.args.iter().any(|c| matches!(c.to_lowercase().as_str(), "/create" | "/change" | "-create" | "-change")) {
            return sn_ask("schtasks with create/change modifies scheduled tasks (persistence primitive)");
        }
    }
    for s in &all {
        let o = s.name.to_lowercase();
        if alias_of(&o).unwrap_or(o) != "foreach-object" {
            continue;
        }
        if has_param(s, "-membername", "-m") {
            return sn_ask("ForEach-Object -MemberName invokes methods by string name which cannot be validated");
        }
        for (m, b) in s.args.iter().enumerate() {
            if s.element_types.as_ref().and_then(|t| t.get(m + 1)) == Some(&"StringConstant") && !b.is_empty() && !b.starts_with('-') {
                return sn_ask("ForEach-Object with positional string argument binds to -MemberName and invokes methods by name");
            }
        }
    }
    for s in &all {
        let o = s.name.to_lowercase();
        if o != "start-process" && o != "saps" && o != "start" {
            continue;
        }
        if has_param(s, "-Verb", "-v") && s.args.iter().any(|c| c.to_lowercase() == "runas") {
            return sn_ask("Command requests elevated privileges");
        }
        if let Some(children) = &s.children {
            for (c, arg) in s.args.iter().enumerate() {
                let m = jp(&strip_continuations(arg));
                if !re(r"^[-\u2013\u2014\u2015/]v[a-z]*:", "i").is_match(&m) {
                    continue;
                }
                for b in children.get(c).and_then(Option::as_ref).into_iter().flatten() {
                    if re(r#"['"\u2018-\u201F\s]"#, "").replace_all(&jp(&b.text), "").to_lowercase() == "runas" {
                        return sn_ask("Command requests elevated privileges");
                    }
                }
            }
        }
        if s.args.iter().any(|c| re(r#"^[-\u2013\u2014\u2015/]v[a-z]*:['"` \u2018-\u201f]*runas['"` \u2018-\u201f]*$"#, "i").is_match(&jp(&strip_continuations(c)))) {
            return sn_ask("Command requests elevated privileges");
        }
        if s.args.iter().any(|c| is_powershell(&q4(c))) {
            return sn_ask("Start-Process launches a nested PowerShell process which cannot be validated");
        }
    }
    if flags.script_blocks {
        if all.iter().any(|c| BLOCK_RUNNERS.contains(&c.name.to_lowercase().as_str())) {
            return sn_ask("Command contains script block with dangerous cmdlet that may execute arbitrary code");
        }
        let formatters = ["where-object", "sort-object", "select-object", "group-object", "format-table", "format-list", "format-wide", "format-custom"];
        let all_format = all.iter().all(|c| {
            let m = c.name.to_lowercase();
            formatters.contains(&m.as_str()) || alias_of(&m).is_some_and(|h| formatters.contains(&h.as_str()))
        });
        if !all_format {
            return sn_ask("Command contains script block that may execute arbitrary code");
        }
    }
    if flags.sub_expressions {
        return sn_ask("Command contains subexpressions $()");
    }
    if flags.expandable_strings {
        return sn_ask("Command contains expandable strings with embedded expressions");
    }
    if flags.splatting {
        return sn_ask("Command uses splatting (@variable)");
    }
    if flags.stop_parsing {
        return sn_ask("Command uses stop-parsing token (--%)");
    }
    if flags.member_invocations {
        return sn_ask("Command invokes .NET methods");
    }
    if let Some(s) = e.type_literals.iter().find(|s| !clm_type(s)) {
        return sn_ask(format!("Command uses .NET type [{s}] outside the ConstrainedLanguage allowlist"));
    }
    if e.variables.iter().any(|h| h.path.to_lowercase().starts_with("env:")) {
        let writers = ["set-item", "si", "new-item", "ni", "remove-item", "ri", "del", "rm", "rd", "rmdir", "erase", "clear-item", "cli", "set-content", "add-content", "ac"];
        if all.iter().any(|o| writers.contains(&o.name.to_lowercase().as_str())) || flags.assignments {
            return sn_ask("Command modifies environment variables");
        }
    }
    for s in &all {
        let o = s.name.to_lowercase();
        if MODULE_LOADERS.contains(&o.as_str()) {
            return sn_ask("Command loads, installs, or downloads a PowerShell module or script, which can execute arbitrary code");
        }
        if (o == "module" || alias_of(&o).unwrap_or(o.clone()) == "get-module") && ro::get_module_loads() {
            return Some(SnAsk { message: GET_MODULE_MESSAGE.into(), rule_proof: true });
        }
    }
    for s in &all {
        let o = s.name.to_lowercase();
        let c = o.rsplit('\\').next().unwrap_or(&o);
        if ["set-alias", "sal", "new-alias", "nal", "set-variable", "sv", "new-variable", "nv"].contains(&c) {
            return sn_ask("Command creates or modifies an alias or variable that can affect future command resolution");
        }
    }
    for s in &all {
        let o = s.name.to_lowercase();
        if ["invoke-wmimethod", "iwmi", "invoke-cimmethod", "icim"].contains(&o.as_str()) {
            return sn_ask(format!("{} can spawn arbitrary processes via WMI/CIM (Win32_Process Create)", s.name));
        }
        let m = o.rsplit(['/', '\\']).next().unwrap_or(&o);
        if m == "wmic" || m == "wmic.exe" {
            return sn_ask("wmic can spawn arbitrary processes (process call create), execute scripts (/format, /translate XSL), or write arbitrary files (/output, /append, /record) via WMI");
        }
    }
    None
}

pub(crate) fn unc(e: &str) -> bool {
    re(r"^[\\/]{2}", "").is_match(e)
}

pub(crate) fn names_network_path(e: &str, o: bool) -> bool {
    if !cfg!(windows) {
        return false;
    }
    if o && unc(e) {
        return true;
    }
    if o && re(r"^-[A-Za-z0-9]", "").is_match(e) {
        let r = re(r"^(?:-[A-Za-z0-9]+)+", "").replace_all(e, "");
        if !r.is_empty() && names_network_path(&r, true) {
            return true;
        }
    }
    let va = re(r"^--?[A-Za-z0-9][\w-]*=", "");
    if o && va.is_match(e) {
        let mut r = e.to_string();
        while va.is_match(&r) {
            r = r[r.find('=').unwrap_or(0) + 1..].to_string();
        }
        if !r.is_empty() && names_network_path(&r, true) {
            return true;
        }
    }
    re(r"\\\\[^ \t\r\n\f\v\\/]+(?:@(?:\d+|ssl))?(?:[\\/]|$|\s)", "i").is_match(e)
        || re(r"(?:^|[^A-Za-z0-9_])[\\/]\?\?(?:[\\/]|$)", "").is_match(e)
        || re(r"(?<!:)//[^ \t\r\n\f\v\\/]+(?:@(?:\d+|ssl))?(?:[\\/]|$|\s)", "i").is_match(e)
        || re(if o { r"(?<![:\w])/\\{1,}[^ \t\r\n\f\v\\/]+[\\/]" } else { r"/\\{2,}[^ \t\r\n\f\v\\/]" }, "").is_match(e)
        || re(if o { r"(?<![:\w])\\{1,}/[^ \t\r\n\f\v\\/]+[\\/]" } else { r"\\{2,}/[^ \t\r\n\f\v\\/]" }, "").is_match(e)
        || re(r"@SSL@\d+", "i").is_match(e)
        || re(r"@\d+@SSL", "i").is_match(e)
        || re(r"DavWWWRoot", "i").is_match(e)
        || re(r"^\\\\(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})[\\/]", "").is_match(e)
        || re(r"^//(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})[\\/]", "").is_match(e)
        || re(r"^\\\\(\[[\da-fA-F:]+\])[\\/]", "").is_match(e)
        || re(r"^//(\[[\da-fA-F:]+\])[\\/]", "").is_match(e)
}

pub(crate) fn suggestions(e: &str) -> Vec<Value> {
    if e.contains('\n') || e.contains('*') {
        return vec![];
    }
    vec![json!({"type": "addRules", "rules": [{"toolName": TOOL, "ruleContent": rules::mt(e)}], "behavior": "allow", "destination": "localSettings"})]
}

fn matching<'r>(command: &str, list: &'r [RuleRef], mode: Mode, allow: bool) -> Option<&'r RuleRef> {
    list.iter().find(|r| rules::rule_covers(&r.content, command, mode, allow))
}

struct Matches<'r> {
    deny: Option<&'r RuleRef>,
    ask: Option<&'r RuleRef>,
    allow: Option<&'r RuleRef>,
}

fn matches<'r>(command: &str, ctx: &'r Ctx, mode: Mode) -> Matches<'r> {
    Matches { deny: matching(command, &ctx.deny, mode, false), ask: matching(command, &ctx.ask, mode, false), allow: matching(command, &ctx.allow, mode, true) }
}

fn denied_message(command: &str) -> String {
    format!("Permission to use {TOOL} with command {command} has been denied.")
}

fn on(command: &str, ctx: &Ctx) -> Decision {
    let o = rules::mt(command);
    let m = matches(o, ctx, Mode::Exact);
    if let Some(r) = m.deny {
        return Decision::rule(Behavior::Deny, denied_message(o), r);
    }
    if let Some(r) = m.ask {
        return Decision::rule(Behavior::Ask, rule_message(r), r);
    }
    if let Some(r) = m.allow {
        return Decision::rule(Behavior::Allow, "", r);
    }
    Decision::other(Behavior::Passthrough, "This command requires approval").with_suggestions(suggestions(o))
}

fn session_ask(d: &Decision) -> bool {
    d.behavior == Behavior::Ask && matches!(&d.why, Some(Why::Rule(r)) if r.source == "session" || r.source == "command")
}

fn xn(command: &str, ctx: &Ctx) -> Decision {
    let o = rules::mt(command);
    let m = on(command, ctx);
    let h = session_ask(&m);
    if m.behavior == Behavior::Deny || (m.behavior == Behavior::Ask && !h) {
        return m;
    }
    let p = matches(o, ctx, Mode::Prefix);
    if let Some(r) = p.deny {
        return Decision::rule(Behavior::Deny, denied_message(o), r);
    }
    if h {
        return m;
    }
    if let Some(r) = p.ask {
        return Decision::rule(Behavior::Ask, rule_message(r), r);
    }
    if m.behavior == Behavior::Allow {
        return m;
    }
    if let Some(r) = p.allow {
        return Decision::rule(Behavior::Allow, "", r);
    }
    Decision::other(Behavior::Passthrough, "This command requires approval").with_suggestions(suggestions(o))
}

fn kept(e: &str) -> bool {
    !ejr(e) && !lda(e)
}

fn rule_words(o: &str) -> Option<Vec<String>> {
    let words = re(r#"('(?:[^']|'')*'|"(?:[^"]|"")*"|[^\s'"]+)(?:\s+|$)"#, "");
    let mut out = Vec::new();
    let mut total = 0;
    let mut pos = 0;
    while let Some(c) = words.captures_from(o, pos) {
        let whole = c.get(0).unwrap();
        if whole.start() != pos || whole.end() == pos {
            break;
        }
        total += whole.end() - whole.start();
        out.push(c.get(1).map(|m| m.as_str().to_string()).unwrap_or_default());
        pos = whole.end();
    }
    (total == o.len()).then_some(out)
}

fn gt(e: &[String]) -> String {
    e.iter().map(|s| {
        let marked: String = s.chars().map(|o| if o == ' ' { '\u{1}' } else if o.is_whitespace() { '\u{2}' } else { o }).collect();
        if marked.is_empty() { "\u{3}".to_string() } else { marked }
    }).collect::<Vec<_>>().join(" ")
}

fn unquoted_rule(e: &str) -> Option<String> {
    let kind = rules::rule_text(e);
    let o = kind.1;
    if !o.contains(['\'', '"']) || o.contains('`') {
        return None;
    }
    let words = rule_words(&o)?;
    let m: Vec<String> = words.iter().map(|b| {
        let inner = if let Some(x) = b.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')) { x.replace("''", "'") } else if let Some(x) = b.strip_prefix('"').and_then(|x| x.strip_suffix('"')) { x.replace("\"\"", "\"") } else { b.clone() };
        parse::ybe(&inner)
    }).collect();
    let h = gt(&m) + if kind.0 == "prefix" { ":*" } else { "" };
    (rules::rule_text(&h).0 == kind.0).then_some(h)
}

fn first_name(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() {
        return String::new();
    }
    let o = parse::parse(s);
    o.statements.iter().flat_map(|st| st.commands.iter().chain(st.nested_commands.iter().flatten())).next().map(|c| c.name.to_lowercase()).unwrap_or_default()
}

struct Sub<'p> {
    text: String,
    element: std::borrow::Cow<'p, Element>,
    statement: Option<&'p Statement>,
    safe_output: bool,
}

fn subcommands<'p>(e: &'p Parsed, s: &str) -> Vec<Sub<'p>> {
    let whole = || vec![Sub { text: s.to_string(), element: std::borrow::Cow::Owned(Element { name: first_name(s), name_type: "unknown", element_type: "CommandAst", text: s.to_string(), ..Element::default() }), statement: None, safe_output: false }];
    if !e.valid {
        return whole();
    }
    let safe = |m: &Element| m.name_type != "application" && ro::is_sink(&m.name) && m.args.is_empty();
    let mut o = Vec::new();
    for c in &e.statements {
        for m in &c.commands {
            if m.element_type != "CommandAst" {
                continue;
            }
            o.push(Sub { text: m.text.clone(), element: std::borrow::Cow::Borrowed(m), statement: Some(c), safe_output: safe(m) });
        }
        for m in c.nested_commands.iter().flatten() {
            o.push(Sub { text: m.text.clone(), element: std::borrow::Cow::Borrowed(m), statement: Some(c), safe_output: safe(m) });
        }
    }
    if o.is_empty() { whole() } else { o }
}

fn converts_to_device(e: &str, dash_folded: bool) -> bool {
    let o = jp(e);
    let c: String = o.chars().map(|ch| match ch { '\u{ff3c}' | '\u{fe68}' | '\u{2216}' | '\u{a5}' | '\u{20a9}' => '\\', '\u{ff0f}' | '\u{2215}' | '\u{2044}' | '\u{b4}' => '/', other => other }).collect();
    let m: String = c.chars().map(|ch| match ch as u32 { 0xff01..=0xff5e => char::from_u32(ch as u32 - 65248).unwrap_or(ch), _ => ch }).map(|ch| if matches!(ch, '\u{2ba}' | '\u{30e}' | '\u{2018}'..='\u{201f}') { '"' } else { ch }).collect();
    let h: String = m.chars().map(|ch| match ch { '\u{589}' | '\u{2236}' => ':', '\u{37e}' => ';', '\u{2017}' | '\u{2261}' | '\u{2264}' | '\u{2265}' | '\u{2550}' => '=', other => other }).collect();
    if names_network_path(&h, true) {
        return true;
    }
    if re(r"[\\/]{2,}", "").find_all(&c).iter().any(|(start, end)| !o.get(*start..).is_some_and(|rest| rest.starts_with(&c[*start..*end]))) {
        return true;
    }
    let q = |x: &str, keep_space: bool| x.chars().map(|ch| if (ch as u32) >= 0x80 && !(keep_space && ch.is_whitespace()) { '?' } else { ch }).collect::<String>();
    let pattern = re(r#"(?:^|[\s"',;=@])(?:(?:/[A-Za-z]*|[-?])[-A-Za-z?]{1,2}:["']?(?:\\\?\?\\|[\\/]{2})|["']?\\\?\?\\)"#, "");
    [q(&h, true), q(&m, true), q(&c, false), q(&c, false)].iter().any(|b| pattern.is_match(&if dash_folded { b.replace('-', "?") } else { b.clone() }))
}

pub(crate) fn check(command: &str, ctx: &Ctx, allowed_subs: &mut Vec<String>) -> Decision {
    let before = allowed_subs.len();
    crate::bash_ast::jsre::checked(|| check_inner(command, ctx, allowed_subs)).unwrap_or_else(|_| {
        allowed_subs.truncate(before);
        Decision::other(Behavior::Deny, crate::permissions::UNFINISHED_CHECK_MSG)
    })
}

fn check_inner(command: &str, ctx: &Ctx, allowed_subs: &mut Vec<String>) -> Decision {
    if ctx.clamped {
        return Decision::new(Behavior::Deny, "Permission to use PowerShell has been denied: this agent carries a per-spawn bashCommandClamp, which scopes shell execution to a fixed set of Bash command forms \u{2014} PowerShell commands cannot match them. Use the clamped Bash forms instead.", Some(Why::Other { reason: "bashCommandClamp".into(), stands_for_deny_rules: false, miss: None }));
    }
    let c = rules::mt(command);
    if c.is_empty() {
        return Decision::new(Behavior::Allow, "", Some(Why::Other { reason: "Empty command is safe".into(), stands_for_deny_rules: false, miss: None }));
    }
    let m = parse::parse(c);
    let h = alias_shadow(&m);
    let y = lo(c, &m, ctx, allowed_subs);
    let g = after_check(y, &m, ctx);
    match h {
        None => g,
        Some(h) if g.behavior == Behavior::Deny => Decision { message: format!("{} {}", g.message, h.message), ..g },
        Some(h) => h,
    }
}

fn shown(e: &str) -> String {
    let plain = crate::policy_helpers::strip_ansi(e);
    let kept: String = plain.chars().filter(|c| !matches!(*c as u32, 0x00..=0x08 | 0x0e..=0x1f | 0x7f..=0x9f)).collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn alias_shadow(e: &Parsed) -> Option<Decision> {
    const PARSE_OK: &[&str] = &["CustomAttributeTypeNotFound", "DscResourceInvalidKeyProperty", "IncompleteString", "ParameterAttributeArgumentNeedsToBeConstant", "ParameterAttributeArgumentNeedsToBeConstantOrScriptBlock", "TypeNotAllowedInDataSection", "TypeNotFound"];
    let writes = re(r"^(?:(?:Remove|Clear|Set|Move|Rename|Copy)-(?:Item|Content|Wmi)|Stop-(?:Process|Service)|Add-Content|New-Item|Invoke-Expression|Tee-Object|Export-(?:Csv|Alias))", "i");
    if (!e.valid && !e.errors.iter().all(|m| PARSE_OK.contains(&m.error_id.as_str()))) || !e.alias_shadows.iter().any(|m| writes.is_match(&m.target)) || !parse::alias_shadow_check_on() {
        return None;
    }
    let o = e.alias_shadows.iter().map(|m| format!("`{}` is an alias of `{}`", shown(&m.name), shown(&m.target))).collect::<Vec<_>>().join(", and ");
    let message = format!("The command was not run. {o}. PowerShell runs an alias before a function, so a call by such a name runs what the alias names, not the function defined here. Rename the function, for example with a Verb-Noun name, and change every call to the new name. Keeping the name is not safe: after Set-Alias, with an [Alias()] attribute, in a script file or after removing the alias, the built-in can still run. Any command that defines this name is refused.");
    Some(Decision::new(Behavior::Deny, message, Some(Why::Safety { reason: format!("{o}, so a call by such a name runs the alias, not the function defined here."), approvable: false, breaker: None, also: vec![] })))
}

fn mentions_get_module(e: &str) -> bool {
    re(r"(?<![\w-])(?:get-module|gmo|module)(?![\w-])", "i").is_match(e)
}

fn lo(s: &str, o: &Parsed, m: &Ctx, h: &mut Vec<String>) -> Decision {
    let y = on(s, m);
    if y.behavior == Behavior::Deny {
        return y;
    }
    let prefix = matches(s, m, Mode::Prefix);
    if let Some(g) = prefix.deny {
        return Decision::rule(Behavior::Deny, denied_message(s), g);
    }
    let fold = Fold::current();
    if o.first_error_id() == MODULE_LOAD_WHILE_PARSING {
        let x = re(r"[*\d]?>&[12]", "").replace_all(&fold.apply(&parse::ybe(s)).replace(['`', '^'], ""), " ");
        let a = format!("{} {}", x.chars().filter(|c| !super::is_quote(*c)).collect::<String>(), x.chars().map(|c| if super::is_quote(c) { ' ' } else { c }).collect::<String>());
        let words: Vec<String> = re(r"[\w-]+", "").find_all(&a).into_iter().map(|(b, e)| tt(&a[b..e])).collect();
        let u = std::iter::once(a.clone()).chain(words).collect::<Vec<_>>().join(" ");
        if re(r"`u\{|[`^][\r\n]", "i").is_match(s) || re(r"\b(?:remove-item|cmd)\b", "").is_match(&u) || m.content_deny_rules {
            return Decision::denies(format!("{} It was not run, because a deny rule is set, or it may remove something or hide what it runs. To run it, reword it without that text.", o.errors[0].message));
        }
    }
    let mut early: Option<Decision> = prefix.ask.map(|r| Decision::rule(Behavior::Ask, rule_message(r), r));
    if early.is_none() && names_network_path(s, false) {
        early = Some(Decision::ask("Command contains a UNC path that could trigger network requests"));
    }
    let get_module = y.behavior == Behavior::Allow && !o.valid && ro::get_module_loads() && [s.to_string(), jp(s), q4(&jp(s))].iter().any(|x| mentions_get_module(x));
    let first_word = s.split(rules::is_word_break).next().unwrap_or("");
    if y.behavior == Behavior::Allow && !o.valid && o.first_error_id() != MODULE_LOAD_WHILE_PARSING && early.is_none() && parse::name_type(first_word) != "application" && !get_module {
        return y;
    }
    if !o.valid {
        return unparsed(s, o, m, early, get_module, fold);
    }
    parsed(s, o, m, h, early, y)
}

fn unparsed(s: &str, o: &Parsed, m: &Ctx, early: Option<Decision>, get_module: bool, fold: Fold) -> Decision {
    let x = jp(&strip_continuations(&re(r"<#[\s\S]*?#>", "").replace_all(s, " ")));
    let mut removes = false;
    let mut protected_word: Option<String> = None;
    let mut ask_rule = early.as_ref().and_then(|d| match &d.why { Some(Why::Rule(r)) => Some(r.clone()), _ => None });
    let home = m.env.home.clone();
    for segment in re(r"[;|\n\r{}()&]+", "").replace_all(&x, "\u{0}").split('\u{0}') {
        let le = segment.trim();
        if le.is_empty() {
            continue;
        }
        let me: Vec<&str> = le.split(rules::is_word_break).collect();
        let mut seen = false;
        let mut keep: Option<Vec<bool>> = None;
        for (at, rt) in me.iter().enumerate() {
            let unquoted = q4(rt);
            if unquoted.is_empty() {
                continue;
            }
            if protected_word.is_none() && !rt.starts_with(is_dash) && protected(rt, &home) {
                protected_word = Some(rt.to_string());
            }
            if !seen && tt(&unquoted) == "remove-item" {
                removes = true;
                seen = true;
                for target in &me[at + 1..] {
                    if target.starts_with(is_dash) {
                        continue;
                    }
                    if protected(target, &home) {
                        return removal_refusal(target, None);
                    }
                }
            }
            let ask_open = ask_rule.is_none() && !m.ask.is_empty();
            if m.deny.is_empty() && !ask_open {
                continue;
            }
            let after = &me[at + 1..];
            let keep = keep.get_or_insert_with(|| me.iter().map(|w| !ejr(&parse::ybe(&q4(w))) && !lda(w)).collect());
            let filtered: Vec<&str> = after.iter().enumerate().filter(|(i, _)| keep[at + 1 + i]).map(|(_, w)| *w).collect();
            let mut tails = vec![after.to_vec()];
            if filtered.len() != after.len() {
                tails.push(filtered);
            }
            let mut names = vec![unquoted.clone()];
            for n in [o_re(rt), n_we(rt)] {
                if !names.contains(&n) {
                    names.push(n);
                }
            }
            for name in &names {
                for tail in &tails {
                    let probe = std::iter::once(name.as_str()).chain(tail.iter().copied()).collect::<Vec<_>>().join(" ");
                    if let Some(rule) = m.deny.iter().find(|r| rules::covers(&r.content, &probe, Mode::Prefix, false, fold)) {
                        return Decision::rule(Behavior::Deny, denied_message(s), rule);
                    }
                    if ask_open && ask_rule.is_none() {
                        ask_rule = m.ask.iter().find(|r| rules::covers(&r.content, &probe, Mode::Prefix, false, fold)).cloned();
                    }
                }
            }
        }
    }
    if removes {
        if let Some(word) = protected_word {
            return removal_refusal(&word, None);
        }
    }
    let with_rule = |d: Decision| match &ask_rule {
        Some(r) if d.behavior == Behavior::Ask && !rule_ask(&d) => Decision { matched_ask_rule: Some(r.clone()), ..d },
        _ => d,
    };
    if o.first_error_id() == MODULE_LOAD_WHILE_PARSING {
        let re_ = format!("{} Allow it only if you trust it.", o.errors[0].message);
        let le = m.block_reads;
        let mut d = Decision::new(Behavior::Ask, re_.clone(), Some(Why::Safety { reason: re_, approvable: false, breaker: Some(if le { "outsideReadsBlocked" } else { "unfinishedCheck" }), also: if le { vec!["unfinishedCheck"] } else { vec![] } }));
        d.suppress_always_allow = true;
        return with_rule(d);
    }
    if let Some(early) = early {
        return with_rule(early);
    }
    let de = if get_module { GET_MODULE_MESSAGE.to_string() } else { format!("Command contains malformed syntax that cannot be parsed: {}", o.errors.first().map(|e| e.message.as_str()).unwrap_or("unknown error")) };
    if m.block_reads {
        return unanalyzable(&de);
    }
    with_rule(Decision::other(Behavior::Ask, de).wrapped(s))
}

fn rule_ask(d: &Decision) -> bool {
    matches!(&d.why, Some(Why::Rule(r)) if r.behavior == "ask") || d.matched_ask_rule.as_ref().is_some_and(|r| r.behavior == "ask")
}

fn removal_refusal(path: &str, message: Option<String>) -> Decision {
    let message = message.unwrap_or_else(|| super::Refusal::removal_message(path));
    Decision::new(Behavior::Deny, message, Some(Why::Safety { reason: super::REMOVAL_REASON.into(), approvable: false, breaker: None, also: vec![] }))
}

fn protected(e: &str, home: &str) -> bool {
    super::protected(e, home)
}

fn parsed(s: &str, o: &Parsed, m: &Ctx, h: &mut Vec<String>, early: Option<Decision>, y: Decision) -> Decision {
    let cwd = m.env.cwd.clone();
    let subs = subcommands(o, s);
    let mut n: Vec<Decision> = Vec::new();
    n.extend(early);
    let l = security(o);
    if let Some(l) = &l {
        if m.block_reads {
            n.push(unanalyzable(&l.message));
        } else {
            n.push(Decision::other(Behavior::Ask, l.message.clone()).with_suggestions(if l.rule_proof { vec![] } else { suggestions(s) }));
        }
    }
    for (flag, reason) in [
        (o.has_using_statements, "Command contains a `using` statement that may load external code (module or assembly)"),
        (o.has_script_requirements, "Command contains a `#Requires` directive that may trigger module loading"),
        (o.has_background_job, "Command uses the background job operator (`&`) which spawns a child PowerShell process"),
    ] {
        if flag {
            n.push(Decision::other(Behavior::Ask, reason).with_suggestions(suggestions(s)));
        }
    }
    let provider = re(r"^(?:[\w.]+\\)?(env|hklm|hkcu|function|alias|variable|cert|wsman|registry)::?", "i");
    let v = |x: &str| {
        let mut a = x.to_string();
        if let Some(c) = a.chars().next() {
            if is_dash(c) || c == '/' {
                if let Some(u) = a.get(1..).and_then(|r| r.find(':')).map(|u| u + 1) {
                    if c != '/' || re(r"^/[A-Za-z]{1,2}:", "").is_match(&a) {
                        a = a[u + 1..].to_string();
                    }
                }
            }
        }
        jp(&strip_continuations(&a))
    };
    let network = |x: &str| names_network_path(x, true) || (cfg!(windows) && re(r"(?<!:)[\\/]{2}[^ \t\r\n\f\v\\/]", "").is_match(x));
    'scan: for x in &o.statements {
        for a in x.commands.iter().filter(|a| a.element_type == "CommandAst").chain(x.nested_commands.iter().flatten()) {
            for u in &a.args {
                let resolved = v(u);
                if provider.is_match(&resolved) {
                    n.push(Decision::ask(format!("Command argument '{u}' uses a non-filesystem provider path and requires approval")));
                    break 'scan;
                }
                if network(&resolved) {
                    n.push(Decision::ask(format!("Command argument '{u}' contains a UNC path that could trigger network requests")));
                    break 'scan;
                }
            }
        }
    }
    let unquoted_denies: Vec<RuleRef> = m.deny.iter().filter_map(|r| unquoted_rule(&r.content).map(|content| RuleRef { content, ..r.clone() })).collect();
    for sub in &subs {
        let a = &sub.element;
        let full = (!a.name.is_empty()).then(|| std::iter::once(a.name.clone()).chain(a.args.iter().cloned()).collect::<Vec<_>>().join(" "));
        let pm = matches(&sub.text, m, Mode::Prefix);
        let (mut j, mut de) = (pm.deny.cloned(), pm.ask.cloned());
        let te: Vec<String> = a.args.iter().filter(|x| kept(x)).cloned().collect();
        let kept_only = (!a.name.is_empty() && te.len() != a.args.len()).then(|| std::iter::once(a.name.clone()).chain(te.iter().cloned()).collect::<Vec<_>>().join(" "));
        for probe in [full.clone(), kept_only].into_iter().flatten() {
            if j.is_some() {
                continue;
            }
            let pm = matches(&probe, m, Mode::Prefix);
            j = pm.deny.cloned();
            de = de.or(pm.ask.cloned());
        }
        if j.is_none() {
            if let Some(typed) = &a.typed_text {
                let re_args = a.typed_args.clone().unwrap_or_else(|| a.args.clone());
                let probes = [
                    typed.clone(),
                    std::iter::once(a.name.clone()).chain(re_args.iter().cloned()).collect::<Vec<_>>().join(" "),
                    std::iter::once(a.name.clone()).chain(re_args.iter().enumerate().filter(|(i, _)| a.args.get(*i).is_some_and(|x| kept(x))).map(|(_, x)| x.clone())).collect::<Vec<_>>().join(" "),
                ];
                let found: Vec<Matches> = probes.iter().map(|p| matches(p, m, Mode::Prefix)).collect();
                j = found.iter().find_map(|f| f.deny.cloned());
                de = de.or(found.iter().find_map(|f| f.ask.cloned()));
            }
        }
        if !a.name.is_empty() {
            for args in [a.args.clone(), te.clone()] {
                if j.is_none() {
                    let probe = gt(&std::iter::once(a.name.clone()).chain(args).collect::<Vec<_>>());
                    j = matching(&probe, &unquoted_denies, Mode::Prefix, false).cloned();
                }
            }
        }
        if let Some(j) = j {
            return Decision::rule(Behavior::Deny, denied_message(s), &j);
        }
        if let Some(de) = de {
            n.push(Decision::rule(Behavior::Ask, rule_message(&de), &de));
        }
    }
    let ee = subs.len() > 1 && subs.iter().any(|x| ro::changes_directory(&x.element.name));
    let q = subs.iter().any(|x| makes_link(&x.element));
    let git = subs.iter().any(|x| tt(&x.element.name) == "git");
    if ee && git {
        n.push(Decision::ask("Compound commands with cd/Set-Location and git require approval to prevent bare repository attacks"));
    }
    if git {
        if let Some(kind) = m.bare_repo {
            n.push(Decision::ask(if kind == "bare-indicators" { "Git command in a directory with bare-repo indicators (HEAD/objects/refs outside a .git/ directory). Git may treat it as a git dir and run config/hooks from here." } else { "The .git file or symlink here redirects to a location that cannot be verified as safe (it may have been planted by an untrusted archive). Git commands need approval." }));
        }
    }
    let untrusted = if git { m.untrusted_checkout.clone() } else { None };
    if git {
        let writes_internal = subs.iter().any(|sub| {
            let z = &sub.element;
            if z.redirections.iter().flatten().any(|r| git_internal(&r.target, m)) {
                return true;
            }
            let ae = tt(&z.name);
            if !WRITERS.contains(&ae.as_str()) {
                return false;
            }
            if z.args.iter().flat_map(|a| comma_parts(a)).any(|a| git_internal(&a, m)) {
                return true;
            }
            if ae == "copy-item" || ae == "move-item" {
                let index = sub.statement.and_then(|st| st.commands.iter().position(|c| std::ptr::eq(c, z.as_ref())));
                let piped = sub.statement.is_some_and(|st| match index { Some(j) => j > 0, None => st.commands.len() > 1 });
                if copy_targets_git(&z.args, piped, m) {
                    return true;
                }
            }
            if let Some(st) = sub.statement {
                for c in &st.commands {
                    if c.element_type != "CommandAst" && git_internal(&c.text, m) {
                        return true;
                    }
                }
            }
            false
        });
        if writes_internal || file_redirections(o).iter().any(|r| git_internal(&r.target, m)) {
            n.push(Decision::ask("Command writes to a git-internal path (HEAD, objects/, refs/, hooks/, .git/) and runs git. This could plant a malicious hook that git then executes."));
        }
        if subs.iter().any(|x| {
            let a = x.element.name.to_lowercase();
            let u = a.rsplit(['\\', '/']).next().unwrap_or(&a).to_string();
            matches!(u.as_str(), "xcopy" | "xcopy.exe" | "robocopy" | "robocopy.exe")
        }) {
            n.push(Decision::ask("Compound command runs a native file copier (xcopy/robocopy) and git. The copier can place files at git-internal paths (HEAD, objects/, refs/) that git then treats as repository state."));
        }
    }
    if cfg!(windows) && subs.len() > 1 {
        let mut written: Vec<String> = file_redirections(o).iter().flat_map(|u| ro::stems(&u.target)).collect();
        let mut shadow: Option<String> = None;
        for sub in &subs {
            let u = &sub.element;
            if ro::spellings(&u.name).iter().any(|(base, stem)| (!stem.is_empty() && written.contains(stem)) || (base != stem && written.contains(base))) {
                shadow = Some(u.name.clone());
                break;
            }
            for r in u.redirections.iter().flatten() {
                written.extend(ro::stems(&r.target));
            }
            if WRITERS.contains(&tt(&u.name).as_str()) {
                for a in u.args.iter().flat_map(|a| comma_parts(a)) {
                    let ae = re(r"^[-\u2013\u2014\u2015]+[A-Za-z]+:?", "").replace_all(&a, "");
                    let j = be(&ae);
                    if !q4(j).is_empty() {
                        written.extend(ro::stems(j));
                    }
                }
            }
        }
        if let Some(a) = shadow {
            n.push(Decision::ask(format!("An earlier sub-command writes a file (./{a}.*) that would shadow the later `{a}` command under Windows PowerShell 5.1 cwd-first resolution.")));
        }
    }
    let archives = ["tar", "tar.exe", "bsdtar", "bsdtar.exe", "unzip", "unzip.exe", "7z", "7z.exe", "7za", "7za.exe", "gzip", "gzip.exe", "gunzip", "gunzip.exe", "expand-archive"];
    if subs.len() > 1 && subs.iter().any(|x| {
        let a = x.element.name.to_lowercase();
        archives.contains(&a.rsplit(['\\', '/']).next().unwrap_or(&a))
    }) {
        n.push(Decision::ask(if git { "Compound command extracts an archive and runs git. Archive contents may plant bare-repository indicators (HEAD, hooks/, refs/) that git then treats as the repository root." } else { "Compound command extracts an archive followed by other commands. Archive contents (symlinks, config files) cannot be validated and may redirect subsequent path operations." }));
    }
    let writes_dot_git = subs.iter().any(|sub| {
        let a = &sub.element;
        if a.redirections.iter().flatten().any(|z| dot_git(&z.target, m)) {
            return true;
        }
        WRITERS.contains(&tt(&a.name).as_str()) && a.args.iter().flat_map(|x| comma_parts(x)).any(|x| dot_git(&x, m))
    }) || file_redirections(o).iter().any(|a| dot_git(&a.target, m));
    if writes_dot_git {
        n.push(Decision::ask("Command writes to .git/ \u{2014} hooks or config planted there execute on the next git operation."));
    }
    let z = super::paths::validate(o, m, ee);
    if z.behavior != Behavior::Passthrough {
        n.push(z);
    }
    if q5(o).iter().any(|x| x.typed_args.is_some() || x.typed_text.is_some()) {
        for typed_only in [false, true] {
            let mut copy = o.clone();
            for st in &mut copy.statements {
                for c in st.commands.iter_mut().chain(st.nested_commands.iter_mut().flatten()) {
                    *c = as_typed(c, typed_only);
                }
            }
            let a = super::paths::validate(&copy, m, ee);
            if a.behavior != Behavior::Passthrough {
                n.push(a);
            }
        }
    }
    let se = match (&y.behavior, &y.why) { (Behavior::Allow, Some(Why::Rule(r))) => Some(r.content.clone()), _ => None };
    let fold = Fold::current();
    let pe = se.as_ref().is_some_and(|se| fold.apply(rules::tn(se).trim()) == fold.apply(s));
    if y.behavior == Behavior::Allow && !subs.is_empty() && (pe || subs.iter().all(|x| x.element.name_type != "application" && !ro::kde(&x.element))) {
        n.push(y.clone());
    }
    if untrusted.is_none() && ro::axn(s, o, &cwd, false) {
        n.push(Decision::new(Behavior::Allow, "", Some(Why::Other { reason: READ_ONLY.into(), stands_for_deny_rules: false, miss: None })));
    }
    if !file_redirections(o).is_empty() {
        n.push(Decision::ask("Command contains file redirections that could write to arbitrary paths").with_suggestions(suggestions(s)));
    }
    if cfg!(windows) {
        let re_arg = subs.iter().filter(|x| ro::sda(&x.element) && (x.element.dash_folded || x.element.args.iter().any(|a| a.chars().any(|c| ('\u{80}'..='\u{ffff}').contains(&c))))).flat_map(|x| x.element.args.iter().filter(|a| converts_to_device(a, x.element.dash_folded)).cloned().collect::<Vec<_>>()).next();
        if let Some(re_arg) = re_arg {
            n.push(Decision::ask(format!("Command argument '{re_arg}' could name a network or device path once Windows converts this command's characters, and requires approval")));
        }
    }
    let mode_result = super::paths::mode_check(s, o, m);
    if mode_result.behavior != Behavior::Passthrough {
        n.push(mode_result);
    }
    if cfg!(windows) && subs.iter().any(|sub| {
        let x = &sub.element;
        let a = tt(&x.name);
        let u = x.name_type == "cmdlet" && !matches!(a.as_str(), "get-uptime" | "join-string") && (ro::on_table(&a) || super::paths::writes_paths(&a));
        x.args.iter().enumerate().any(|(oe, z)| {
            let ae = x.element_types.as_ref().and_then(|t| t.get(oe + 1)) == Some(&"StringConstant");
            if ae && u {
                return false;
            }
            let j = jp(z);
            let de = if ae { re(r#"(^|[^\\])"+"#, "").replace_all(&j, "$1") } else { q4(&j) };
            [j.clone(), de.clone(), v(&de)].iter().any(|te| network(te))
        })
    }) {
        n.push(Decision::ask("A command argument may be read as a network (UNC) path, which could trigger network requests"));
    }
    if let Some(ve) = n.iter().find(|x| x.behavior == Behavior::Deny) {
        return ve.clone();
    }
    let ue = n.iter().find(|x| x.behavior == Behavior::Ask && jl(&x.why)).or_else(|| if l.as_ref().is_some_and(|l| l.rule_proof) { n.iter().find(|x| x.behavior == Behavior::Ask && matches!(x.why, Some(Why::Safety { .. }))) } else { None }).or_else(|| n.iter().find(|x| x.behavior == Behavior::Ask));
    if let Some(ue) = ue {
        let x = ue.clone().wrapped(s);
        if !rule_ask(&x) {
            if let Some(r) = n.iter().find_map(|a| match &a.why { Some(Why::Rule(r)) if a.behavior == Behavior::Ask && r.behavior == "ask" => Some(r.clone()), _ => None }) {
                return Decision { matched_ask_rule: Some(r), ..x };
            }
        }
        return x;
    }
    if let Some(ae) = n.iter().find(|x| x.behavior == Behavior::Allow) {
        return ae.clone();
    }
    per_command(s, o, m, h, &subs, ee, q, untrusted)
}

const READ_ONLY: &str = "Command is read-only and safe to execute";
const READ_ONLY_SOME: &str = "All pipeline commands are individually allowed, some only by the read-only allowlist";

const WRITERS: &[&str] = &["new-item", "set-content", "add-content", "out-file", "copy-item", "move-item", "rename-item", "expand-archive", "invoke-webrequest", "invoke-restmethod", "tee-object", "export-csv", "export-clixml"];

fn comma_parts(e: &str) -> Vec<String> {
    if !e.contains(',') {
        return vec![e.to_string()];
    }
    std::iter::once(e.to_string()).chain(e.split(',').map(str::to_string)).collect()
}

pub(crate) fn makes_link(e: &Element) -> bool {
    if tt(&e.name) != "new-item" {
        return false;
    }
    for (o, c) in e.args.iter().enumerate() {
        if c.is_empty() {
            continue;
        }
        let first = c.chars().next().unwrap();
        let h = if is_dash(first) || first == '/' { format!("-{}", &c[first.len_utf8()..]) } else { c.clone() }.to_lowercase();
        let b = h.get(1..).and_then(|r| r.find(':')).map(|b| b + 1);
        let y = match b { Some(b) => &h[..b], None => &h[..] };
        let g = jp(&strip_continuations(y)).to_lowercase();
        let named = g.chars().count() >= 3 && ("-itemtype".starts_with(&g) || "-type".starts_with(&g));
        if !named {
            continue;
        }
        let r = match b { Some(b) => h[b + 1..].to_string(), None => e.args.get(o + 1).map(|x| x.to_lowercase()).unwrap_or_default() };
        let value = q4(be(&jp(&strip_continuations(&r)))).to_lowercase();
        if value.contains(['?', '*', '[', ']', '(', '$']) {
            return true;
        }
        if !value.is_empty() && ["symboliclink", "junction", "hardlink"].iter().any(|s| s.starts_with(&value)) {
            return true;
        }
    }
    false
}

fn as_typed(e: &Element, string_dashes: bool) -> Element {
    let mut s = Element { args: e.typed_args.clone().unwrap_or_else(|| e.args.clone()), text: e.typed_text.clone().unwrap_or_else(|| e.text.clone()), typed_args: None, typed_text: None, ..e.clone() };
    if string_dashes && ro::soo(e) {
        if let Some(types) = &s.element_types {
            s.element_types = Some(types.iter().enumerate().map(|(c, o)| if c > 0 && s.args.get(c - 1).is_some_and(|a| ro::k2o(a)) { "StringConstant" } else { *o }).collect());
        }
    }
    s
}

fn git_internal(e: &str, m: &Ctx) -> bool {
    super::paths::git_internal(e, m)
}

fn dot_git(e: &str, m: &Ctx) -> bool {
    super::paths::dot_git(e, m)
}

fn copy_targets_git(args: &[String], piped: bool, m: &Ctx) -> bool {
    super::paths::copy_targets_git(args, piped, m)
}

#[allow(clippy::too_many_arguments)]
fn per_command(s: &str, o: &Parsed, m: &Ctx, h: &mut Vec<String>, subs: &[Sub], ee: bool, q: bool, j: Option<String>) -> Decision {
    let cwd = m.env.cwd.clone();
    let fold = Fold::current();
    let ke: Vec<&Sub> = subs.iter().filter(|sub| {
        if sub.safe_output {
            return false;
        }
        let x = &sub.element;
        if x.name_type == "application" {
            return true;
        }
        if tt(&x.name) == "set-location" && !x.args.is_empty() {
            if crate::config::growthbook_safe_gate("tengu_plumb_kestrel", true) {
                return true;
            }
            if let Some(z) = x.args.iter().find(|a| a.is_empty() || !a.starts_with(is_dash)) {
                if perm::resolve(&cwd, z) == cwd {
                    return false;
                }
            }
        }
        true
    }).collect();
    let name_mode = |x: &Element| -> Option<bool> {
        if x.name_type == "application" {
            return None;
        }
        let a = x.name.to_lowercase();
        let u = tt(&a);
        let verb = u.find('-').filter(|z| *z > 0).map(|z| &u[..z]);
        Some(u != a || verb.is_some_and(|v| ro::VERBS.contains(&v)))
    };
    let writes_vars = |x: &Element| name_mode(x).is_some_and(|full| {
        let types = x.element_types.as_deref();
        ro::roo(&x.args, types, full) || ro::ooo(&x.args, types, full)
    });
    let (mut fe, mut read_only_used): (Vec<String>, bool) = (Vec::new(), false);
    let (mut oe, mut pe_set): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let mut ce: Vec<*const Statement> = Vec::new();
    let mark = |st: Option<&Statement>, ce: &mut Vec<*const Statement>| {
        if let Some(st) = st {
            ce.push(st as *const _);
        }
    };
    for sub in ke {
        let (x, a, u) = (&sub.text, sub.element.as_ref(), sub.statement);
        if a.typed_text.is_some() {
            oe.push(x.clone());
        }
        let oe_ = xn(x, m);
        if oe_.behavior == Behavior::Deny {
            return Decision { message: denied_message(s), ..oe_ };
        }
        if oe_.behavior == Behavior::Ask {
            mark(u, &mut ce);
            fe.push(x.clone());
            continue;
        }
        let mut by_name = false;
        if oe_.behavior == Behavior::Allow && a.name_type == "application" {
            let de = fold.apply(&a.name);
            let te = fold.apply(&o_re(&rn(x, fold)));
            if !de.is_empty() && te == de {
                let allows = matches(x, m, Mode::Prefix);
                by_name = m.allow.iter().filter(|r| rules::rule_covers(&r.content, x, Mode::Prefix, true)).any(|r| {
                    let (_, le) = rules::rule_text(&r.content);
                    fold.apply(&o_re(&rn(&le, fold))) == de
                });
                let _ = allows;
            }
        }
        if oe_.behavior == Behavior::Allow && (a.name_type != "application" || by_name) && !q {
            if ro::kde(a) || writes_vars(a) {
                mark(u, &mut ce);
                fe.push(x.clone());
                oe.push(x.clone());
                continue;
            }
            if let Some(typed) = &a.typed_text {
                if xn(typed, m).behavior != Behavior::Allow {
                    mark(u, &mut ce);
                    fe.push(x.clone());
                    continue;
                }
            }
            h.push(x.clone());
            continue;
        }
        if oe_.behavior == Behavior::Allow {
            mark(u, &mut ce);
            fe.push(x.clone());
            continue;
        }
        if let Some(st) = u.filter(|st| !ee && !q && ro::plain_pipeline(st) && ro::pct(a, &cwd, false)) {
            if j.is_none() || tt(&a.name) != "git" {
                read_only_used = true;
                let _ = st;
                continue;
            }
            pe_set.push(x.clone());
        } else if j.is_some() && tt(&a.name) == "git" && a.typed_text.is_some() && ro::pct(a, &cwd, true) {
            pe_set.push(x.clone());
        }
        if let Some(st) = u.filter(|_| !ee && !q) {
            let single = Parsed { valid: true, errors: vec![], variables: o.variables.clone(), has_stop_parsing: o.has_stop_parsing, original_command: x.clone(), statements: vec![st.clone()], type_literals: vec![], has_using_statements: false, has_script_requirements: false, has_background_job: false, alias_shadows: vec![] };
            if super::paths::mode_check(x, &single, m).behavior == Behavior::Allow {
                h.push(x.clone());
                continue;
            }
        }
        mark(u, &mut ce);
        fe.push(x.clone());
        if writes_vars(a) {
            oe.push(x.clone());
        }
    }
    let mut xe: Vec<String> = Vec::new();
    for x in &o.statements {
        if !ro::plain_pipeline(x) && !ce.contains(&(x as *const _)) && !fe.contains(&x.text) {
            fe.push(x.text.clone());
            xe.push(x.text.clone());
        }
    }
    if fe.is_empty() {
        if sbe(o).script_blocks {
            let x = Decision::new(Behavior::Ask, not_granted(), Some(Why::Other { reason: "Pipeline consists of output-formatting cmdlets with script blocks \u{2014} block content cannot be verified".into(), stands_for_deny_rules: false, miss: None }));
            return x.wrapped(s);
        }
        let reason = if read_only_used || ro::axn(s, o, &cwd, true) { READ_ONLY_SOME } else { "All pipeline commands are individually allowed" };
        return Decision::new(Behavior::Allow, "", Some(Why::Other { reason: reason.into(), stands_for_deny_rules: false, miss: None }));
    }
    let untrusted = !pe_set.is_empty();
    let reason = if untrusted { j.clone().unwrap_or_else(|| "This command requires approval".into()) } else { "This command requires approval".into() };
    let why = Why::Other { reason: reason.clone(), stands_for_deny_rules: false, miss: untrusted.then_some("git-untrusted-checkout") };
    let mut ze: Vec<Value> = Vec::new();
    for x in &fe {
        if xe.contains(x) && x != s {
            continue;
        }
        if oe.contains(x) && x != s {
            if *x == parse::ybe(s) {
                ze.extend(suggestions(s));
            }
            continue;
        }
        ze.extend(suggestions(x));
    }
    let ie = Decision::new(Behavior::Passthrough, reason, Some(why)).with_suggestions(if untrusted { vec![] } else { ze });
    ie.wrapped(s)
}

fn rn(e: &str, fold: Fold) -> String {
    let c = if ro::hazy_peach() { e.trim_start_matches(['\t', '\n', '\u{b}', '\u{c}', '\r', ' ']) } else { e.trim_start() };
    match c.chars().next() {
        Some(m @ ('"' | '\'')) => {
            let b = c[1..].find(m).map(|h| h + 2).unwrap_or(c.len());
            fold.apply(&c[..b])
        }
        _ => {
            let word = if ro::hazy_peach() { c.split(['\t', '\n', '\u{b}', '\u{c}', '\r', ' ']).next() } else { c.split(char::is_whitespace).next() };
            fold.apply(word.unwrap_or(""))
        }
    }
}

fn after_check(e: Decision, c: &Parsed, ctx: &Ctx) -> Decision {
    let h = ctx.block_reads;
    let skip = if h { e.behavior == Behavior::Deny || jl(&e.why) } else { e.behavior != Behavior::Allow || matches!(e.why, Some(Why::Rule(_))) };
    if skip || !crate::config::growthbook_safe_gate("tengu_witty_muffin", true) {
        return e;
    }
    let b = cfg!(windows);
    let cwd = ctx.env.cwd.clone();
    for st in &c.statements {
        let (mut r, mut under) = (false, false);
        for s in st.commands.iter().chain(st.nested_commands.iter().flatten()) {
            let o = tt(&s.name);
            let n = super::paths::spec(&o);
            let mut l: Option<String> = None;
            if ro::soo(s) {
                l = super::paths::native_reads(s, ctx);
            } else if let Some(n) = n.filter(|n| n.value_params.contains(&"-filter")) {
                let paths = super::paths::bound(s).paths;
                let i = s.args.iter().enumerate().position(|(g, _)| n.path_params.iter().any(|p| et(s, g, p)));
                let leads = s.args.iter().enumerate().any(|(g, b_)| {
                    b_.contains(['\\', '/', '`'])
                        && (et(s, g, "-filter")
                            || (g > 0 && et(s, g - 1, "-filter") && !re(r":.", "s").is_match(&s.args[g - 1]))
                            || (o == "get-childitem" && paths.len() > 1 && paths.contains(b_) && (Some(g) != i.map(|i| i + 1) || i.and_then(|i| s.args.get(i)).is_some_and(|x| x.contains(':')))))
                });
                if leads {
                    l = Some("has a filter that can lead out of its path".into());
                }
            }
            if n.is_some() && (under || (r && !["select-string", "out-file", "set-content", "add-content", "tee-object", "export-csv"].contains(&o.as_str()))) {
                l.get_or_insert_with(|| "receives names that PowerShell may read as another path".into());
            }
            if let Some(l) = l {
                let v = if h { computed(&s.name) } else { Decision::ask(format!("{} {l}. This requires approval.", s.name)) };
                let original = c.original_command.clone();
                return Decision { why: Some(Why::Sub(vec![(original, v.clone())])), ..v };
            }
            let w = o == "get-childitem";
            r = r || s.redirections.iter().flatten().any(|v| v.is_merging) || (w && (!b || (0..s.args.len()).any(|i| et(s, i, "-name"))));
            under = under || (w && !b && (0..s.args.len()).any(|i| et(s, i, "-include") || et(s, i, "-exclude") || ["-recurse", "-depth", "-s"].iter().any(|p| et(s, i, p))) && super::paths::bound(s).paths.iter().any(|p| p != "."));
            let _ = &cwd;
        }
    }
    e
}

fn et(e: &Element, s: usize, o: &str) -> bool {
    let c = e.args.get(s).map(String::as_str).unwrap_or("");
    let m = c.split(':').next().unwrap_or("").to_lowercase();
    wqe(c, e.element_types.as_ref().and_then(|t| t.get(s + 1)).copied()) && m.chars().count() > 1 && o.starts_with(&m)
}
