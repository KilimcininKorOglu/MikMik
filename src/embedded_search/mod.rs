#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub const EXECPATH_ENV: &str = "CLAUDE_CODE_EXECPATH";

static SEARCH_OPT_IN: AtomicBool = AtomicBool::new(false);

pub fn set_opt_in(tools: &[String], allowed: &[String]) {
    SEARCH_OPT_IN.store(names_search_tool(tools, allowed), Ordering::Relaxed);
}

fn names_search_tool(tools: &[String], allowed: &[String]) -> bool {
    let names = |list: &[String]| -> Vec<String> {
        list.iter()
            .flat_map(|arg| arg.split([',', ' ']).map(str::to_string).collect::<Vec<_>>())
            .map(|rule| rule.split('(').next().unwrap_or_default().trim().to_string())
            .filter(|name| !name.is_empty())
            .collect()
    };
    names(tools).into_iter().chain(names(allowed)).any(|name| name == "Glob" || name == "Grep")
}

pub fn enabled() -> bool {
    let on = if cfg!(windows) {
        crate::env_registry::env_bool("EMBEDDED_SEARCH_TOOLS")
    } else {
        cfg!(any(target_os = "macos", target_os = "linux"))
    };
    gate(on, SEARCH_OPT_IN.load(Ordering::Relaxed), entrypoint().as_deref())
}

fn gate(on: bool, opted_in: bool, entrypoint: Option<&str>) -> bool {
    on && !opted_in && entrypoint != Some("local-agent")
}

fn entrypoint() -> Option<String> {
    #[cfg(test)]
    if let Some(value) = tests::ENTRYPOINT.with(|value| value.borrow().clone()) {
        return Some(value);
    }
    crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").ok()
}

const TOOLS: &[&str] = if cfg!(any(target_os = "macos", target_os = "linux")) {
    &["bfs", "ugrep", "rg"]
} else if cfg!(target_env = "msvc") {
    &["ugrep", "rg"]
} else {
    &["rg"]
};

pub fn hides_search_tools() -> bool {
    enabled() && (!cfg!(windows) || crate::platform::shell::git_bash().is_some())
}

pub fn prompt_wording(text: &str) -> std::borrow::Cow<'_, str> {
    if hides_search_tools() {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(with_search_tools(text))
}

fn with_search_tools(text: &str) -> String {
    const WORDING: [(&str, &str); 6] = [
        ("- Use `find` via Bash for broad file pattern matching", "- Use Glob for broad file pattern matching"),
        ("- Use `grep` via Bash for searching file contents with regex", "- Use Grep for searching file contents with regex"),
        ("(ls, git status, git log, git diff, find, grep, cat, head, tail)", "(ls, git status, git log, git diff, find, cat, head, tail)"),
        ("conventions using `find`, `grep`, and Read", "conventions using Glob, Grep, and Read"),
        ("when relevant using Read, `find`, and `grep`", "when relevant using Read, Glob, and Grep"),
        ("`grep` via the Bash tool for a specific symbol", "the Grep tool for a specific symbol"),
    ];
    WORDING.iter().fold(text.to_string(), |text, (hidden, shown)| text.replace(hidden, shown))
}

pub fn guide_tools() -> Vec<String> {
    let tools: &[&str] = if hides_search_tools() {
        &["Bash", "Read", "WebFetch", "WebSearch"]
    } else {
        &["Glob", "Grep", "Read", "WebFetch", "WebSearch"]
    };
    tools.iter().map(|tool| tool.to_string()).collect()
}

pub fn other_apps_data() -> Vec<PathBuf> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let on = crate::config::growthbook_pinned("tengu_vivid_harbor").is_none_or(|value| match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(flag) => flag,
        serde_json::Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0 && !number.is_nan()),
        serde_json::Value::String(text) => !text.is_empty(),
        _ => true,
    });
    let Some(home) = crate::platform::home_dir().filter(|_| on) else { return Vec::new() };
    let mut homes = vec![home.clone()];
    if let Ok(real) = crate::platform::canonicalize(&home) {
        if real != home {
            homes.push(real);
        }
    }
    homes.iter().flat_map(|home| ["Containers", "Group Containers"].map(|name| home.join("Library").join(name))).collect()
}

pub fn skips_other_apps_data() -> bool {
    enabled() && !other_apps_data().is_empty()
}

pub fn exec_path() -> PathBuf {
    let path = std::env::current_exe().unwrap_or_default();
    crate::platform::canonicalize(&path).unwrap_or(path)
}

const ZSH_TEST: &str = "[[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]";
const NO_RG: &str = "! 'hash' rg 2>/dev/null && ! 'typeset' -f rg >/dev/null 2>&1";
const NO_CRASH_REPORTS: &str = "if local +r -x BUN_ENABLE_CRASH_REPORTING 2>/dev/null; then BUN_ENABLE_CRASH_REPORTING=0; fi; ";
const VCS_DIRS: [&str; 6] = [".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];
const SYSTEM_GREP_OPTIONS: [&str; 12] = [
    "-*-filter*", "-*-pager*", "-*-view*", "-*-format-open*", "-*-config*", "---*", "-@*", "-*-save-config*", "-[Zz]*",
    "-[!-]*[Zz]*", "--null", "--null-data",
];
const ALL_ARGS: &str = "${1+\"$@\"}";
/// The zsh subshell's first command: `jobs -Z` renames the subshell to `_`
/// so a `pkill -f`/`pgrep -f` pattern cannot match it (bash rejects the
/// option and the `!` keeps the line going).
const ZSH_RENAME: &str = "! \\builtin jobs -Z \\_ 2>/dev/null; ";
/// What grep's arguments ask for that the embedded ugrep reads differently
/// (2.1.346): a pattern file (`f`), an anchor in a basic pattern (`a`), or
/// `-v` with `-q`/`-l` (`v`, `q`, `l`) runs the system grep instead; an
/// ignore-files, hidden, perl, recursive or directory option (`u`, `k`)
/// keeps ugrep. The verdict ends in `$_cc_m`.
const GREP_MODE_SCAN: &str = r#"  local _cc_w _cc_m _cc_o || return 2
  \builtin unset _cc_w _cc_m _cc_o || return 2
  local +i _cc_w _cc_m _cc_o
  _cc_m= _cc_o=
  for _cc_w in ${1+"$@"}; do
    if [[ -n $_cc_o ]]; then [[ $_cc_o == -- ]] || _cc_o=; else
      case "$_cc_w" in --) _cc_o=-- ;; -[ef]|-[!-]*[ef]|--file|--regexp) _cc_o=1 ;; esac
      case "$_cc_w" in --*ignore-files*|--*hidden|--perl*|-P*|-[!-]*P*) _cc_m="$_cc_m u" ;; esac
      case "$_cc_w" in --*recursive|--dir*|-[dDrR]*|-[!-]*[rR]*) _cc_m="$_cc_m k" ;; esac
      case "$_cc_w" in --ext*|--fix*|-[EF]*|-[!-]*[EF]*) _cc_m="$_cc_m e" ;; esac
      case "$_cc_w" in --inv*|-v*|-[!-]*v*) _cc_m="$_cc_m v" ;; esac
      case "$_cc_w" in --quiet|--silent|-q*|-[!-]*q*) _cc_m="$_cc_m q" ;; esac
      case "$_cc_w" in --files-with*|-[lL]*|-[!-]*[lL]*) _cc_m="$_cc_m l" ;; esac
      case "$_cc_w" in --file|--file=*) _cc_m="$_cc_m f" ;; -f*|-[!-]*f*) [[ ${_cc_w%%f*} == *[eABCmdD]* ]] || _cc_m="$_cc_m f" ;; esac
    fi
    [[ $_cc_m == *a* ]] || case "$_cc_w" in '$'[!\\\)\|]*|*[!\\]'$'[!\\\)\|]*|*[!\\\[\(\|]'^'*) _cc_m="$_cc_m a" ;; esac
  done
  [[ $_cc_m != *v* || ! /dev/fd/1 -ef /dev/null ]] || _cc_m="$_cc_m q"
  case "$_cc_m" in *e*) _cc_m="${_cc_m//a/}" ;; esac
  case "$_cc_m" in *[uk]*) _cc_m= ;; esac"#;
/// A file-listing grep (`-l`/`-L`) runs ugrep on one thread with GNU grep's
/// `--directories=read`.
const GREP_LIST_FILES: &str = "    case \"$_cc_m\" in *l*) set -- -J1 --directories=read ${1+\"$@\"} ;; esac";

#[derive(Clone, Debug)]
pub(crate) struct Shell {
    pub exec_path: String,
    pub local_bin: PathBuf,
    pub windows: bool,
    pub own_path_first: bool,
    pub zsh_subshell: bool,
    pub argv0_only: bool,
    pub other_apps_data: Vec<PathBuf>,
}

impl Shell {
    pub fn current() -> Self {
        let windows = cfg!(windows);
        Shell {
            exec_path: exec_path().to_string_lossy().into_owned(),
            local_bin: crate::platform::home_dir().unwrap_or_default().join(".local").join("bin"),
            windows,
            own_path_first: crate::flags::on("tengu_playful_dusk"),
            zsh_subshell: !windows && crate::config::growthbook_safe_gate("bot_protected_tengu_warm_puddle", true),
            argv0_only: windows && crate::config::growthbook_safe_gate("bot_protected_tengu_linear_stream", true),
            other_apps_data: other_apps_data(),
        }
    }
}

fn quote(word: &str) -> String {
    crate::chrome::shell_quote(&[word.to_string()])
}

fn quote_all(words: &[String]) -> String {
    crate::chrome::shell_quote(words)
}

fn returning_subshell(command: &str) -> String {
    format!("( {ZSH_RENAME}{command} || \\builtin return \"$(( $? > 127 ? 2 : $? ))\" )")
}

pub(crate) fn guarded(shell: &Shell, command: &str) -> String {
    if shell.zsh_subshell {
        format!("if {ZSH_TEST}; then {}; else {command}; fi", returning_subshell(command))
    } else {
        command.to_string()
    }
}

fn run_as(shell: &Shell, binary: &str, tool: &str, args: &str, argv0_only: bool) -> Vec<String> {
    if argv0_only {
        return vec![format!("  ARGV0={tool} {binary} {args}")];
    }
    let prefix = if tool == "ugrep" { NO_CRASH_REPORTS } else { "" };
    let zsh_run = format!("{prefix}ARGV0={tool} {binary} {args}");
    vec![
        format!("  if {}; then", if shell.zsh_subshell { ZSH_TEST } else { "[[ -n ${ZSH_VERSION:-} ]]" }),
        format!("    {}", if shell.zsh_subshell { returning_subshell(&zsh_run) } else { zsh_run }),
        "  elif [[ \"$OSTYPE\" == \"msys\" ]] || [[ \"$OSTYPE\" == \"cygwin\" ]] || [[ \"$OSTYPE\" == \"win32\" ]]; then".to_string(),
        format!("    ARGV0={tool} {binary} {args}"),
        "  else".to_string(),
        format!("    ({prefix}exec -a {tool} {binary} {args})"),
        "  fi".to_string(),
    ]
}

fn shadow(shell: &Shell, name: &str, tool: &str, fixed: &[String], system: &[&str], prelude: &[String]) -> String {
    let args = if fixed.is_empty() { ALL_ARGS.to_string() } else { format!("{} {ALL_ARGS}", fixed.join(" ")) };
    let fallback = guarded(shell, &format!("command {name} {ALL_ARGS}"));
    let installed = shell.local_bin.join(if shell.windows { "claude.exe" } else { "claude" });
    let installed = installed.to_string_lossy();
    let installed = if shell.windows { crate::platform::shell::to_posix_path(&installed) } else { installed.into_owned() };
    let installed = quote(&installed);
    let own = quote(&shell.exec_path);
    let mut lines = vec![format!("function {name} {{")];
    if !system.is_empty() {
        lines.push("  local _cc_a".to_string());
        lines.push(format!("  for _cc_a in {ALL_ARGS}; do"));
        lines.push(format!("    case \"$_cc_a\" in {}) {fallback}; return ;; esac", system.join("|")));
        lines.push("  done".to_string());
        lines.push(GREP_MODE_SCAN.to_string());
        lines.push(format!("  case \"$_cc_m\" in *f*|*a*|*v*[ql]*|*[ql]*v*) {fallback}; return ;; esac"));
    }
    if shell.own_path_first {
        lines.push(format!("  if [[ -x {own} ]]; then"));
        lines.extend(prelude.iter().cloned());
        lines.extend(run_as(shell, &own, tool, &args, shell.argv0_only));
        lines.push(format!("  elif [[ -x {installed} ]]; then"));
        lines.extend(prelude.iter().cloned());
        lines.extend(run_as(shell, &installed, tool, &args, shell.argv0_only));
        lines.push(format!("  else {fallback}; fi"));
    } else {
        lines.push(format!("  local _cc_bin=\"${{{EXECPATH_ENV}:-}}\""));
        lines.push(format!("  [[ -x $_cc_bin ]] || _cc_bin={installed}"));
        lines.push(format!("  if [[ ! -x $_cc_bin ]]; then {fallback}; return; fi"));
        lines.extend(prelude.iter().cloned());
        lines.extend(run_as(shell, "\"$_cc_bin\"", tool, &args, shell.argv0_only));
    }
    lines.push("}".to_string());
    lines.join("\n")
}

fn basename(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn other_apps_prelude(command: &str, data: &[PathBuf]) -> Vec<String> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut names: Vec<String> = Vec::new();
    for path in data {
        push_unique(&mut names, basename(path));
    }
    let mut parents: Vec<String> = Vec::new();
    for path in data {
        let mut folder = path.parent();
        while let Some(current) = folder {
            let Some(up) = current.parent() else { break };
            push_unique(&mut parents, current.to_string_lossy().into_owned());
            folder = Some(up);
        }
    }
    let mut named: Vec<String> = Vec::new();
    for name in names.iter().filter(|name| !names.iter().any(|other| other != *name && name.contains(other.as_str()))) {
        let mut spellings = vec![name.clone()];
        push_unique(&mut spellings, name.to_lowercase());
        for spelling in spellings {
            push_unique(&mut named, spelling);
        }
    }
    let named = named.iter().map(|name| format!("*{}*", quote(name))).collect::<Vec<_>>().join("|");
    let mut roots = parents.clone();
    roots.push("/".to_string());
    let root_words = roots
        .iter()
        .flat_map(|root| if root == "/" { vec!["/".to_string()] } else { vec![quote(root), format!("{}/", quote(root))] })
        .collect::<Vec<_>>()
        .join("|");
    let here_tests = roots.iter().map(|root| format!(". -ef {}", quote(root))).collect::<Vec<_>>().join(" || ");
    let find = command == "find";
    let rg = command == "rg";
    let mut lines = vec![
        "    local _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2".to_string(),
        "    \\builtin unset _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2".to_string(),
        "    local +i _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare".to_string(),
        "    _cc_named= _cc_tell= _cc_root= _cc_here= _cc_bare=".to_string(),
        format!(
            "    for _cc_word in {ALL_ARGS}; do case \"$_cc_word\" in {named}{}) _cc_named=1 ;; {root_words}) _cc_root=1 ;; .|./) _cc_here=1 ;;{} esac; done",
            if find { "|-exec|-execdir|-ok|-okdir|-delete|-rm|-fprint|-fprint0|-fprintf|-fls|-print0" } else { "" },
            if find { "" } else if rg {
                " --files) _cc_bare=x ;; -*) ;; *) _cc_bare=x${_cc_bare:+x} ;;"
            } else {
                " -[rR]*|-[!-]*[rR]*|--recursive|--dereference-recursive) _cc_tell=1 ;; -*) ;; *) _cc_bare=x${_cc_bare:+x} ;;"
            },
        ),
        "    _cc_word=".to_string(),
    ];
    if !find {
        lines.push("    if [[ -n $_cc_root && ( -n $_cc_here || -z $_cc_bare ) ]]; then _cc_named=1; fi".to_string());
    }
    lines.push(if find {
        "    case \"${1--print}\" in -[a-z][a-z]*|'('|'!') _cc_here=1 ;; esac".to_string()
    } else if rg {
        "    _cc_tell=1; if [[ $_cc_bare == x && -c /dev/fd/0 ]]; then _cc_here=1; fi".to_string()
    } else {
        "    if [[ $_cc_bare == x ]]; then _cc_here=1; fi".to_string()
    });
    lines.push("    if [[ -z $_cc_named ]]; then".to_string());
    if find {
        let mut seen: Vec<String> = Vec::new();
        for path in data {
            let name = basename(path);
            if seen.contains(&name) {
                continue;
            }
            seen.push(name.clone());
            let path = path.to_string_lossy().into_owned();
            let exclude = ["-exclude", "(", "-type", "d", "-name", &name, "-iname", &name, "-samefile", &path, ")"].map(str::to_string);
            lines.push(format!("      if [[ -e {} ]]; then _cc_tell=1; set -- {} {ALL_ARGS}; fi", quote(&path), quote_all(&exclude)));
        }
    } else {
        for root in &roots {
            let prefix = if root == "/" { "/".to_string() } else { format!("{root}/") };
            let mut excludes = Vec::new();
            for path in data {
                let path = path.to_string_lossy();
                let Some(rel) = path.strip_prefix(&prefix) else { continue };
                let mut escaped = String::with_capacity(rel.len());
                for ch in rel.chars() {
                    if matches!(ch, '\\' | '*' | '?' | '[' | ']' | '{' | '}') {
                        escaped.push('\\');
                    }
                    escaped.push(ch);
                }
                if rg {
                    excludes.push(format!("--glob=!/{escaped}"));
                    if root == "/" {
                        excludes.push(format!("--glob=!//{escaped}"));
                    }
                } else {
                    excludes.push(format!("--exclude-dir=/{escaped}"));
                }
            }
            lines.push(format!(
                "      if [[ {}. -ef {} ]]; then set -- {} {ALL_ARGS}; fi",
                if root == "/" { "-n $_cc_root || " } else { "" },
                quote(root),
                quote_all(&excludes)
            ));
        }
    }
    let told = format!(
        "{command}: skips {} (data from other apps). To search one, give its path.",
        names.iter().map(|name| format!("~/Library/{name}")).collect::<Vec<_>>().join(" and ")
    );
    lines.push(format!(
        "      if [[ -n $_cc_tell && ( -n $_cc_root || ( -n $_cc_here && ( {here_tests} ) ) ) ]]; then _cc_word=$(printf '%s\\n' {} >&2) || true; fi",
        quote(&told)
    ));
    lines.push("    fi".to_string());
    lines
}

fn grep_prelude(data: &[PathBuf]) -> Vec<String> {
    let mut lines = other_apps_prelude("grep", data);
    lines.push(GREP_LIST_FILES.to_string());
    lines
}

fn find_grep_functions(shell: &Shell) -> String {
    let find_fixed = ["-S", "dfs", "-regextype", "findutils-default"].map(str::to_string);
    let mut grep_fixed = ["-G", "--ignore-files", "--hidden", "-I", "--encoding=UTF-8"].map(str::to_string).to_vec();
    grep_fixed.extend(VCS_DIRS.iter().map(|dir| format!("--exclude-dir={dir}")));
    [
        "unalias find 2>/dev/null || true".to_string(),
        "unalias grep 2>/dev/null || true".to_string(),
        shadow(shell, "find", "bfs", &find_fixed, &[], &other_apps_prelude("find", &shell.other_apps_data)),
        shadow(shell, "grep", "ugrep", &grep_fixed, &SYSTEM_GREP_OPTIONS, &grep_prelude(&shell.other_apps_data)),
    ]
    .join("\n")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ripgrep {
    Embedded,
    System(String),
}

impl Ripgrep {
    pub fn current() -> Self {
        let falsy = crate::runtime_env::var("USE_BUILTIN_RIPGREP")
            .is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"));
        match crate::platform::which("rg").filter(|_| falsy) {
            Some(path) => Ripgrep::System(path.to_string_lossy().into_owned()),
            None => Ripgrep::Embedded,
        }
    }
}

pub(crate) fn snapshot_section(shell: &Shell, ripgrep: &Ripgrep, shadow_find_grep: bool) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push("# Check for rg availability".to_string());
    lines.push(format!("if {NO_RG}; then"));
    match ripgrep {
        Ripgrep::Embedded => {
            let prelude = other_apps_prelude("rg", &shell.other_apps_data);
            lines.push(format!("  {}", shadow(shell, "rg", "rg", &[], &[], &prelude)));
        }
        Ripgrep::System(path) => lines.push(format!("  alias rg='{}'", quote(path).replace('\'', "'\\''"))),
    }
    lines.push("fi".to_string());
    if shadow_find_grep {
        lines.push("# Shadow find/grep with embedded bfs/ugrep".to_string());
        lines.push(find_grep_functions(shell));
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

pub fn current_snapshot_section() -> String {
    snapshot_section(&Shell::current(), &Ripgrep::current(), enabled())
}

fn started_as() -> Option<&'static str> {
    let named = |name: &str| {
        let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
        let name = if cfg!(windows) { name.strip_suffix(".exe").unwrap_or(name) } else { name };
        TOOLS.iter().copied().find(|tool| *tool == name)
    };
    crate::argv::args_os()
        .next()
        .and_then(|arg| named(&arg.to_string_lossy()))
        .or_else(|| crate::runtime_env::var("ARGV0").ok().and_then(|value| named(&value)))
}

pub fn dispatch() {
    let Some(tool) = started_as() else { return };
    // SAFETY: called first thing in `main`, before any other thread exists.
    unsafe { std::env::remove_var("ARGV0") };
    let args: Vec<OsString> = crate::argv::args_os().skip(1).collect();
    let code = match tool {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        "bfs" => claude_embedded_search::bfs(args),
        #[cfg(any(target_os = "macos", target_os = "linux", target_env = "msvc"))]
        "ugrep" => claude_embedded_search::ugrep(args),
        _ => claude_embedded_search::rg(args),
    };
    std::process::exit(code);
}
