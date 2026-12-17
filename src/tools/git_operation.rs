use std::collections::HashSet;
use std::future::Future;
use std::rc::Rc;
use std::sync::LazyLock;

use serde_json::{json, Map, Value};

use crate::bash_ast::jsre::{checked, re, Re};

macro_rules! js {
    ($name:ident, $src:expr) => {
        js!($name, $src, "");
    };
    ($name:ident, $src:expr, $flags:expr) => {
        static $name: LazyLock<Re> = LazyLock::new(|| re(&$src, $flags));
    };
}

struct Gated {
    needles: &'static [&'static str],
    any: bool,
    pattern: LazyLock<Re>,
}

impl Gated {
    fn pattern(&self, text: &str) -> Option<&Re> {
        let holds = |needle: &&str| text.contains(*needle);
        let held = if self.any { self.needles.iter().any(holds) } else { self.needles.iter().all(holds) };
        held.then(|| &*self.pattern)
    }

    fn is_match(&self, text: &str) -> bool {
        self.pattern(text).is_some_and(|pattern| pattern.is_match(text))
    }

    fn find_from(&self, text: &str, pos: usize) -> Option<(usize, usize)> {
        self.pattern(text)?.find_from(text, pos)
    }

    fn find_all(&self, text: &str) -> Vec<(usize, usize)> {
        self.pattern(text).map_or_else(Vec::new, |pattern| pattern.find_all(text))
    }

    fn captures<'t>(&self, text: &'t str) -> Option<fancy_regex::Captures<'t>> {
        self.pattern(text)?.captures(text)
    }
}

macro_rules! gated {
    ($name:ident, [$($needle:literal),+], $src:expr) => {
        static $name: Gated = Gated { needles: &[$($needle),+], any: false, pattern: LazyLock::new(|| re(&$src, "")) };
    };
    ($name:ident, any [$($needle:literal),+], $src:expr) => {
        static $name: Gated = Gated { needles: &[$($needle),+], any: true, pattern: LazyLock::new(|| re(&$src, "")) };
    };
}

fn git_verb(verb: &str, tail: &str) -> String {
    format!(r"\bgit(?:(?:\s+-[cC]\s+\S+|\s+--[^\s=]+=\S+)(?<!\bgit))*\s+{verb}\b{tail}")
}

gated!(COMMIT, ["commit"], git_verb("commit", ""));
gated!(CHERRY_PICK, ["cherry-pick"], git_verb("cherry-pick", ""));
gated!(PUSH, ["push"], git_verb("push", ""));
gated!(MERGE, ["merge"], git_verb("merge", "(?!-)"));
gated!(REBASE, ["rebase"], git_verb("rebase", ""));
js!(DRY_RUN, r"(?:^|\s)(?:-n|--dry-run)(?=\s|$)");
gated!(GH_OR_GLAB, any ["gh", "glab"], r"\b(?:gh|glab)\b");
js!(COMMIT_LINE, r"^\[(?:([\w./-]+)|detached HEAD)(?: \(root-commit\))? ([0-9a-f]{4,})\]", "m");
js!(PUSHED_REF, r"^[^\S\n\r\u2028\u2029]*(?:[+\-*!=]\s*)?(?:\[new branch\]|[0-9a-f]+\.\.+[0-9a-f]+)\s+(\S+)\s*->\s*(\S+)", "m");
js!(ERASE_LINE, r"\x1b\[[0-9;]*K");
js!(TO_COLUMN, r"\x1b\[[0-9]*G");
js!(SEGMENT_END, r"[&|;\n]");
js!(MERGE_DONE, r"(Fast-forward|Merge made by)");
js!(REBASE_DONE, r"Successfully rebased");
js!(UNSAFE_REF_WORD, r"^(?:[\d*]*[<>]|#)|[(`]|\\$|''.");
js!(PLAIN_REF, r#"^[^"'$<>*?\\]+$"#);
js!(VALUED_OPTION, r"^(?:-[efinqv]*[CFsxX]|--(?:cleanup|empty|exec|file|into-name|message|strategy|strategy-option|trailer|whitespace))$");
js!(MERGE_MESSAGE_OPTION, r"^-[envq]*m$");
js!(LINE_CONTINUATION, r"[\\`]\r?\n");
js!(REF_SEGMENT_END, r"[&|;)\n]");
js!(WHITESPACE, r"\s+");
js!(PR_URL, r#"https?:\/\/[^/\s"]+\/([^\s"]+?)\/(?:pull|pull-requests|-\/merge_requests)\/(\d+)"#);
js!(PR_PATH, r"\/(?:pull|pull-requests|-\/merge_requests)\/\d+");
js!(URL_WORD_BREAK, r#"[\s"]+"#);
js!(PR_MENTION, r"[Pp]ull request (?:(\S+)#)?#?(\d{1,9})\b");
js!(PR_REFUSED, r"\bX Pull request ");
js!(MERGED_ANSWER, r#"\bmerged"?: ?true\b|^true\r?$"#, "im");
js!(GH_ERROR, r#"(?:^|\})gh: |"documentation_url""#, "m");
js!(HTML_URL, r#""html_url": ?"([^"\s]+)"|^(http\S+)\r?$"#, "m");
gated!(GH_WORD, ["gh"], r"\bgh\s");
gated!(GH_API, ["gh", "api"], r"\bgh\s+api\b");
js!(PULLS_COLLECTION, r"^/?repos/(?:[^/]+/[^/]+|\$[^/]+)/pulls$");
js!(PULL_MERGE, r"^/?repos/(?:[^/]+/[^/]+|\$[^/]+)/pulls/(\d{1,9})/merge$");
js!(DISABLE_AUTO, r"--disable-auto\b");
js!(AUTO, r"--auto\b");
js!(UNDO, r"--undo\b");
js!(READY, r"--ready\b");
js!(DRAFT, r"--draft\b");
js!(AMEND, r"--amend\b");

macro_rules! gh_pr {
    ($verb:literal, $action:literal) => {
        (Gated { needles: &["gh", $verb], any: false, pattern: LazyLock::new(|| re(concat!(r"\bgh\s+pr\s+", $verb, r"\b"), "")) }, $action)
    };
}

static GH_VERBS: [(Gated, &str); 7] = [
    gh_pr!("create", "created"),
    gh_pr!("edit", "edited"),
    gh_pr!("merge", "merged"),
    gh_pr!("comment", "commented"),
    gh_pr!("close", "closed"),
    gh_pr!("reopen", "reopened"),
    gh_pr!("ready", "ready"),
];

macro_rules! glab_mr {
    ($verb:literal, $action:literal) => {
        (Gated { needles: &["glab", $verb], any: false, pattern: LazyLock::new(|| re(concat!(r"\bglab\s+mr\s+", $verb, r"\b"), "")) }, $action)
    };
}

static GLAB_VERBS: [(Gated, &str); 6] = [
    glab_mr!("create", "created"),
    glab_mr!("update", "edited"),
    glab_mr!("merge", "merged"),
    glab_mr!("note", "commented"),
    glab_mr!("close", "closed"),
    glab_mr!("reopen", "reopened"),
];

pub(crate) fn classify(command: &str, output: &str) -> Option<Value> {
    if !command.contains("git") && !command.contains("gh") && !command.contains("glab") {
        return None;
    }
    let mut found = Map::new();
    let cherry_pick = CHERRY_PICK.is_match(command);
    if COMMIT.is_match(command) || cherry_pick {
        if let Some((sha, branch)) = commit_line(output) {
            let kind = if cherry_pick {
                "cherry-picked"
            } else if AMEND.is_match(command) {
                "amended"
            } else {
                "committed"
            };
            let mut commit = json!({"sha": sha, "kind": kind});
            if let Some(branch) = branch {
                commit["branch"] = json!(branch);
            }
            found.insert("commit".into(), commit);
        }
    }
    if PUSH.is_match(command) && !DRY_RUN.is_match(&push_args(command)) {
        let pushed = pushed_refs(output).into_iter().next().or_else(|| {
            PUSHED_REF.captures_all(output).into_iter().find_map(|groups| {
                let source = groups.get(1).copied().flatten().map(|(a, b)| &output[a..b]).unwrap_or_default();
                let destination = groups.get(2).copied().flatten().map(|(a, b)| &output[a..b])?;
                (!destination.ends_with(&format!("/{source}"))).then(|| destination.to_string())
            })
        });
        if let Some(branch) = pushed {
            found.insert("push".into(), json!({"branch": branch}));
        }
    }
    for action in merged_or_rebased(command, output) {
        if let Some(reference) = integrated_ref(command, action) {
            found.insert("branch".into(), json!({"ref": reference, "action": action}));
        }
    }
    let mut pr = None;
    if let Some(action) = pr_action(command).filter(|action| !gh_refused(action, output)) {
        if let Some(link) = last_pr_link(output) {
            pr = Some(json!({"number": link.number, "url": link.url, "action": action}));
        } else if GH_VERBS.iter().any(|(verb, _)| verb.is_match(command)) {
            if let Some(number) = PR_MENTION.captures(output).and_then(|caps| caps.get(2)).and_then(|m| m.as_str().parse::<u64>().ok()) {
                pr = Some(json!({"number": number, "action": action}));
            }
        }
        if let Some(pr) = pr.as_mut() {
            let number = pr["number"].as_u64().unwrap_or_default();
            if already_done(action, number, output) {
                pr["changed"] = json!(false);
            }
        }
    }
    if let Some(pr) = pr.or_else(|| api_pr(command, output)) {
        found.insert("pr".into(), pr);
    }
    (!found.is_empty()).then_some(Value::Object(found))
}

fn plain_lines(text: &str) -> String {
    let text = ERASE_LINE.replace_all(text, "");
    TO_COLUMN.replace_all(&text, "\n").replace('\r', "\n")
}

pub(crate) fn commit_line(output: &str) -> Option<(String, Option<String>)> {
    let plain = plain_lines(output);
    let caps = COMMIT_LINE.captures(&plain)?;
    let sha = caps.get(2)?.as_str().to_string();
    Some((sha, caps.get(1).map(|m| m.as_str().to_string())))
}

fn push_args(command: &str) -> String {
    let Some((_, end)) = PUSH.find_from(command, 0) else { return String::new() };
    let rest = &command[end..];
    let rest = PUSH.find_from(rest, 0).map_or(rest, |(start, _)| &rest[..start]);
    SEGMENT_END.find_from(rest, 0).map_or(rest, |(start, _)| &rest[..start]).to_string()
}

fn pushed_refs(output: &str) -> Vec<String> {
    let plain = plain_lines(output);
    let lines: Vec<&str> = plain.split('\n').filter(|line| !line.is_empty()).collect();
    let mut refs: Vec<String> = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        if !line.starts_with("To ") {
            continue;
        }
        for line in lines[at + 1..].iter().take_while(|line| line.starts_with(|ch: char| ch.is_whitespace())) {
            if let Some(destination) = PUSHED_REF.captures(line).and_then(|caps| caps.get(2)) {
                if !refs.iter().any(|seen| seen == destination.as_str()) {
                    refs.push(destination.as_str().to_string());
                }
            }
        }
    }
    refs
}

fn merged_or_rebased(command: &str, output: &str) -> Vec<&'static str> {
    let mut done = Vec::new();
    if MERGE.is_match(command) && MERGE_DONE.is_match(output) {
        done.push("merged");
    }
    if REBASE.is_match(command) && REBASE_DONE.is_match(output) {
        done.push("rebased");
    }
    done
}

fn integrated_ref(command: &str, action: &str) -> Option<String> {
    let verb: &Gated = if action == "merged" { &MERGE } else { &REBASE };
    let unquoted = quotes_replaced(command, |_| "''".to_string());
    let text = if verb.is_match(&unquoted) { unquoted.as_str() } else { command };
    let (_, end) = verb.find_from(text, 0)?;
    let rest = quotes_replaced(&text[end..], |_| "''".to_string());
    let rest = LINE_CONTINUATION.replace_all(&rest, " ");
    let rest = REF_SEGMENT_END.find_from(&rest, 0).map_or(rest.as_str(), |(start, _)| &rest[..start]).trim();
    let mut takes_value = false;
    for word in split_js(&WHITESPACE, rest) {
        if UNSAFE_REF_WORD.is_match(word) {
            return None;
        }
        if !takes_value && !word.starts_with('-') {
            return PLAIN_REF.is_match(word).then(|| word.to_string());
        }
        takes_value = !takes_value && (VALUED_OPTION.is_match(word) || action == "merged" && MERGE_MESSAGE_OPTION.is_match(word));
    }
    None
}

fn split_js<'t>(sep: &Re, text: &'t str) -> Vec<&'t str> {
    let mut parts = Vec::new();
    let mut at = 0;
    for (start, end) in sep.find_all(text) {
        if end == start {
            continue;
        }
        parts.push(&text[at..start]);
        at = end;
    }
    parts.push(&text[at..]);
    parts
}

fn pr_action(command: &str) -> Option<&'static str> {
    if !GH_OR_GLAB.is_match(command) {
        return None;
    }
    let gh = GH_VERBS.iter().find(|(verb, _)| verb.is_match(command)).map(|(_, action)| *action);
    let unquoted = quotes_replaced(command, |_| " ".to_string());
    match gh {
        Some("merged") if DISABLE_AUTO.is_match(&unquoted) => return Some("auto-merge-disabled"),
        Some("merged") if AUTO.is_match(&unquoted) => return Some("auto-merge-enabled"),
        Some("ready") if UNDO.is_match(&unquoted) => return Some("draft"),
        Some(action) => return Some(action),
        None => {}
    }
    let glab = GLAB_VERBS.iter().find(|(verb, _)| verb.is_match(command)).map(|(_, action)| *action);
    match glab {
        Some("edited") if READY.is_match(&unquoted) => Some("ready"),
        Some("edited") if DRAFT.is_match(&unquoted) => Some("draft"),
        other => other,
    }
}

fn gh_refused(action: &str, output: &str) -> bool {
    !matches!(action, "created" | "edited" | "commented") && PR_REFUSED.is_match(output)
}

fn already_done(action: &str, number: u64, output: &str) -> bool {
    let states = match action {
        "merged" | "auto-merge-enabled" | "auto-merge-disabled" => "merged|queued to merge",
        "closed" => "closed|merged",
        "reopened" => "open|merged",
        "ready" => r#""ready for review""#,
        "draft" => r#""in draft""#,
        _ => return false,
    };
    re(&format!(r"! Pull request [^\s#]*#{number}\b.{{0,300}} (?:is|was) already (?:{states})$"), "m").is_match(output)
}

#[derive(Debug, PartialEq)]
pub(crate) struct PrLink {
    pub number: u64,
    pub url: String,
    pub repository: String,
}

fn pr_urls(text: &str) -> Vec<String> {
    if PR_PATH.find_from(text, 0).is_none() {
        return Vec::new();
    }
    split_js(&URL_WORD_BREAK, text)
        .into_iter()
        .flat_map(|word| {
            let Some(&(_, end)) = PR_PATH.find_all(word).last() else { return Vec::new() };
            let prefix = &word[..end];
            PR_URL.find_all(prefix).into_iter().map(|(a, b)| prefix[a..b].to_string()).collect()
        })
        .collect()
}

fn pr_link(url: &str) -> Option<PrLink> {
    let caps = PR_URL.captures(url).or_else(|| GERRIT_URL.captures(url))?;
    let (repository, number) = (caps.get(1)?, caps.get(2)?);
    let whole = caps.get(0)?.as_str();
    if repository.as_str().is_empty() || number.as_str().len() > 9 || whole.len() > 2048 {
        return None;
    }
    Some(PrLink { number: number.as_str().parse().ok()?, url: whole.to_string(), repository: repository.as_str().to_string() })
}

fn last_pr_link(output: &str) -> Option<PrLink> {
    pr_link(pr_urls(output).last()?)
}

fn distinct_pr_links(text: &str, cap: usize) -> Vec<PrLink> {
    let mut links: Vec<PrLink> = Vec::new();
    for link in pr_urls(text).iter().filter_map(|url| pr_link(url)) {
        links.retain(|seen| seen.url != link.url);
        links.push(link);
    }
    let skip = links.len().saturating_sub(cap);
    links.into_iter().skip(skip).collect()
}

fn single_gh(command: &str) -> bool {
    GH_WORD.find_all(command).len() == 1
}

fn api_pr(command: &str, output: &str) -> Option<Value> {
    if let Some(number) = api_merged(command, output) {
        return Some(json!({"number": number, "action": "merged"}));
    }
    if !single_gh(command) || !api_creates_pr(command) || GH_ERROR.is_match(output) {
        return None;
    }
    let urls: Vec<&str> = HTML_URL
        .captures_all(output)
        .into_iter()
        .filter_map(|groups| groups.get(1).copied().flatten().or_else(|| groups.get(2).copied().flatten()))
        .map(|(a, b)| &output[a..b])
        .collect();
    let mut links = distinct_pr_links(&urls.join(" "), 10).into_iter();
    let link = links.next()?;
    links.next().is_none().then(|| json!({"number": link.number, "url": link.url, "action": "created"}))
}

fn api_merged(command: &str, output: &str) -> Option<u64> {
    let answered = output.contains("Pull Request successfully merged") || single_gh(command) && MERGED_ANSWER.is_match(output);
    if !answered || GH_ERROR.is_match(output) {
        return None;
    }
    let numbers: Vec<String> = gh_api_calls(command)
        .into_iter()
        .filter(|call| call.method.as_deref() == Some("PUT"))
        .flat_map(|call| call.args)
        .filter_map(|arg| PULL_MERGE.captures(&arg).and_then(|caps| caps.get(1)).map(|m| m.as_str().to_string()))
        .collect();
    match numbers.as_slice() {
        [number] => number.parse().ok(),
        _ => None,
    }
}

fn api_creates_pr(command: &str) -> bool {
    gh_api_calls(command).into_iter().any(|call| call.method.as_deref() == Some("POST") && call.args.iter().any(|arg| PULLS_COLLECTION.is_match(arg)))
}

gated!(CURL, ["curl"], r"\bcurl\b");
js!(CURL_POST_FLAG, r"-X\s*POST\b", "i");
js!(CURL_REQUEST_POST, r"--request\s*=?\s*POST\b", "i");
js!(CURL_DATA, r"\s-d\s");
js!(CURL_PR_COLLECTION, r#"https?:\/\/[^\s'"]*\/(?:pulls|pull-requests|merge[-_]requests)(?!\/\d)"#, "i");

fn pr_posted(command: &str, verb_seen: bool) -> bool {
    CURL.is_match(command)
        && (CURL_POST_FLAG.is_match(command) || CURL_REQUEST_POST.is_match(command) || CURL_DATA.is_match(command))
        && CURL_PR_COLLECTION.is_match(command)
        || !verb_seen && api_creates_pr(command)
}

#[derive(Debug, PartialEq)]
pub(crate) struct Published {
    pub link: PrLink,
    pub action: &'static str,
    pub branch: Option<String>,
    pub links_session: bool,
}

const PATH_SEGMENT: &str = r"(?!\.{1,2}(?:/|$))[A-Za-z0-9_.][\w.-]*";
const HOST_NAME: &str = r"[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?)*";
static FORGE_CHANGE: LazyLock<Re> = LazyLock::new(|| {
    let s = PATH_SEGMENT;
    re(&format!(r"^https?://{HOST_NAME}(?::\d{{1,5}})?/(?:{s}/{s}/(?:pull|pull-requests|cr)|projects/{s}/repos/{s}/pull-requests|(?:{s}/)+{s}/-/merge_requests)/\d+$"), "")
});
static GERRIT_CHANGE: LazyLock<Re> =
    LazyLock::new(|| re(&format!(r"^https://[a-z0-9-]+-review\.googlesource\.com/c/(?:{PATH_SEGMENT}/)*{PATH_SEGMENT}/\+/\d{{1,9}}$"), ""));
js!(BRANCH_NAME, r"^(?!HEAD$)(?!-)(?!.*@\{)[A-Za-z0-9._\/+@#-]{1,255}$");
fn gerrit_url() -> String {
    format!(r"https://[a-z0-9-]+-review\.googlesource\.com/c/((?:{PATH_SEGMENT}/)*{PATH_SEGMENT})/\+/(\d{{1,9}})(?!\d)")
}
static GERRIT_URL: LazyLock<Re> = LazyLock::new(|| re(&gerrit_url(), ""));
static GERRIT_REMOTE: LazyLock<Re> = LazyLock::new(|| re(&format!(r"^remote:\s+({})", gerrit_url()), "m"));
js!(GITLAB_REMOTE, r#"^remote:[ \t]+View merge request for \S+:[ \t]*\r?\n[ \t]*remote:[ \t]+(https?:\/\/[^/\s"]+\/[^\s"]+?\/-\/merge_requests\/\d{1,9})(?!\d)"#, "m");
static OWNER_REPO: LazyLock<Re> = LazyLock::new(|| re(&format!("^{PATH_SEGMENT}/{PATH_SEGMENT}$"), ""));
gated!(PR_CHECKOUT, ["gh", "checkout"], r"\bgh\s+pr\s+checkout\b[^&|;]*\s(\d+)(?=\s|$|[&|;])");
gated!(CL_UPLOAD, ["upload"], git_verb(r"cl\s+upload", ""));
js!(CHECK_LINE, "^\u{2713}.*$", "m");
gated!(LOOKUP_AGAIN, any ["git", "gh", "glab", "curl"], r"\b(?:git|gh|glab|curl)\b");
js!(URL_SCHEME, r"^[a-z][a-z0-9+.-]*:\/\/", "i");

fn linkable(url: &str) -> bool {
    url.len() <= 2048 && (FORGE_CHANGE.is_match(url) || GERRIT_CHANGE.is_match(url))
}

fn valid_branch(name: &str) -> bool {
    BRANCH_NAME.is_match(name)
        && !name.contains("..")
        && !name.ends_with('.')
        && name.split('/').all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

fn provider(url: &str) -> &'static str {
    if url.contains("/-/merge_requests/") {
        return "gitlab";
    }
    if GERRIT_CHANGE.is_match(url) {
        return "gerrit";
    }
    if url.contains("/pull-requests/") {
        return "bitbucket";
    }
    let authority = url.split_once("://").map_or("", |(_, rest)| rest.split('/').next().unwrap_or_default());
    let host = authority.rsplit('@').next().unwrap_or_default().split(':').next().unwrap_or_default().to_ascii_lowercase();
    let mut host = host.as_str();
    while let Some(rest) = host.strip_prefix("www.") {
        host = rest;
    }
    if host == "github.com" { "github" } else { "github-enterprise" }
}

impl Published {
    pub(crate) fn event(&self) -> Value {
        let provider = provider(&self.link.url);
        let mut event = json!({
            "type": "system",
            "subtype": "code_change_published",
            "provider": provider,
            "url": self.link.url,
            "repo": self.link.repository,
            "identifier": self.link.number.to_string(),
            "action": self.action,
        });
        if let Some(branch) = self.branch.as_deref().filter(|branch| (provider == "gerrit" || self.action == "created") && valid_branch(branch)) {
            event["branch"] = json!(branch);
        }
        event
    }
}

fn last_verb_action(command: &str) -> Option<&'static str> {
    if !GH_OR_GLAB.is_match(command) {
        return None;
    }
    let at = GH_VERBS.iter().chain(GLAB_VERBS.iter()).filter_map(|(verb, _)| verb.find_all(command).last().map(|&(start, _)| start)).max()?;
    pr_action(&command[at..])
}

js!(TOOL_WORDS, r"\b(?:gh|glab)\s+\S+(?:\s+\S+)?");
js!(CREATE_WORDS, r"^gh\s+pr\s+create$|^glab\s+mr\s+create$");
js!(HARMLESS_WORDS, r"^(?:gh|glab)\s+(?:auth|config)\b|^(?:gh|glab)\s+api\s+\/?user$");
js!(MERGE_OR_READY_WORDS, r"^gh\s+pr\s+(?:merge|ready)$");
gated!(MERGE_OR_READY, ["gh"], r"\bgh\s+pr\s+(?:merge|ready)\b");

fn only_creates(command: &str, extra: Option<&Re>) -> bool {
    let words: Vec<&str> = TOOL_WORDS.find_all(command).into_iter().map(|(start, end)| &command[start..end]).collect();
    !command.contains("--dry-run")
        && words.iter().any(|word| CREATE_WORDS.is_match(word))
        && words.iter().all(|word| CREATE_WORDS.is_match(word) || HARMLESS_WORDS.is_match(word) || extra.is_some_and(|extra| extra.is_match(word)))
}

fn merges_what_it_created(command: &str, output: &str) -> bool {
    let Some(link) = last_pr_link(output) else { return false };
    MERGE_OR_READY.is_match(command)
        && last_verb_action(command) != Some("created")
        && only_creates(command, Some(&MERGE_OR_READY_WORDS))
        && !output.contains("already exists")
        && output.split('\n').any(|line| line.trim_end() == link.url)
        && crate::flags::on("tengu_lucky_tarjan")
}

js!(SIMPLE_STEP, r"^\s*(?:$|(?:gh|cd|git\s+(?:add|commit|push|checkout|switch))\s[^(`]*$)");
js!(STEP_SEPARATOR, r"[;|&\n]");
js!(REDIRECT_BOTH, r">&|&>");

fn only_simple_steps(command: &str) -> bool {
    let text = quotes_replaced(command, |_| "''".to_string()).replace("\\\n", " ");
    let text = REDIRECT_BOTH.replace_all(&text, ">");
    split_js(&STEP_SEPARATOR, &text).into_iter().all(|step| SIMPLE_STEP.is_match(&format!("{step} ")))
}

gated!(GH_CREATE, ["gh", "create"], r"\bgh\s+pr\s+create\b");
gated!(GLAB_CREATE, ["glab", "create"], r"\bglab\s+mr\s+create\b");
js!(HEAD_FLAG, r"(?:^|\s)(?:--head|-H)(?==|\s)");
js!(SOURCE_BRANCH_FLAG, r"(?:^|\s)(?:--source-branch|-s)(?==|\s)");
js!(FLAG_VALUE, r#"^(?:=|\s+)(?:"([^"\\$`]*)"|'([^']*)'|([^\s"'`$;&|]+))"#);
js!(OWNER_PREFIX, r"^[^:]*:");

fn created_from(command: &str, gh: bool, working_branch: &dyn Fn() -> Option<String>) -> Option<String> {
    let blanked = quotes_replaced(command, |len| " ".repeat(len));
    let &(at, _) = (if gh { &GH_CREATE } else { &GLAB_CREATE }).find_all(&blanked).last()?;
    let rest = &blanked[at..];
    let segment = &rest[..SEGMENT_END.find_from(rest, 0).map_or(rest.len(), |(start, _)| start)];
    if let Some((_, flag_end)) = (if gh { &HEAD_FLAG } else { &SOURCE_BRANCH_FLAG }).find_from(segment, 0) {
        let tail = &command[at + flag_end..];
        let value = FLAG_VALUE.captures(tail).and_then(|caps| caps.get(1).or_else(|| caps.get(2)).or_else(|| caps.get(3)).map(|m| m.as_str().to_string()));
        let value = value.map(|value| if gh { OWNER_PREFIX.replace_all(&value, "") } else { value });
        if let Some(value) = value.filter(|value| !value.is_empty() && valid_branch(value)) {
            return Some(value);
        }
    }
    working_branch()
}

fn opened(output: &str, action: &'static str, earlier: bool, branch: Option<String>, again: bool, found: &mut Vec<Published>) {
    let Some(link) = last_pr_link(output) else { return };
    let announced = |link: PrLink| Published { link, action: "created", branch: None, links_session: false };
    if earlier {
        let mut links = distinct_pr_links(output, 10);
        links.pop();
        found.extend(links.into_iter().map(announced));
    }
    if again {
        found.extend(distinct_pr_links(output, 10).pop().map(announced));
    }
    found.push(Published { link, action, branch, links_session: true });
}

pub(crate) fn published(command: &str, output: &str, succeeded: bool, working_branch: &dyn Fn() -> Option<String>) -> Vec<Published> {
    let mut found = Vec::new();
    if !succeeded {
        // `merges_what_it_created` needs `MERGE_OR_READY` in the command:
        // without it the steps are not split.
        if MERGE_OR_READY.is_match(command) && only_simple_steps(command) && merges_what_it_created(command, output) {
            opened(output, "created", false, None, false, &mut found);
        }
        return found.into_iter().filter(|change| linkable(&change.link.url)).collect();
    }
    let tool = GH_OR_GLAB.is_match(command);
    let gh = GH_VERBS.iter().find(|(verb, _)| tool && verb.is_match(command)).map(|(_, action)| *action);
    let glab = GLAB_VERBS.iter().find(|(verb, _)| tool && verb.is_match(command)).map(|(_, action)| *action);
    let last = last_verb_action(command);
    let refused = last.is_some_and(|action| gh_refused(action, output));
    let action = if refused { Some("created") } else { last };
    if gh == Some("created") {
        let action = action.unwrap_or("created");
        let again = action != "created" && merges_what_it_created(command, output);
        opened(output, action, only_creates(command, None), created_from(command, true, working_branch), again, &mut found);
    } else if glab == Some("created") {
        opened(output, action.unwrap_or("created"), only_creates(command, None), created_from(command, false, working_branch), false, &mut found);
    } else if let Some(action) = action.filter(|_| !output.is_empty() && !refused) {
        found.extend(last_pr_link(output).map(|link| Published { link, action, branch: None, links_session: true }));
    }
    if PR_CHECKOUT.find_from(command, 0).is_none() {
        let mut pushed = remote_changes(command, output, gh.is_some() || glab.is_some());
        if let Some(last) = pushed.pop() {
            found.extend(pushed.into_iter().map(|link| Published { link, action: "pushed", branch: None, links_session: false }));
            let branch = if provider(&last.url) == "gerrit" { working_branch() } else { None };
            found.push(Published { link: last, action: "pushed", branch, links_session: true });
        }
    }
    if pr_posted(command, gh.is_some() || glab.is_some()) {
        opened(output, "created", false, None, false, &mut found);
    }
    found.into_iter().filter(|change| linkable(&change.link.url)).collect()
}

pub(crate) fn announce(rt: &std::sync::Arc<super::Runtime>, events: &tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>, session_id: &str, command: &str, output: &str, succeeded: bool) {
    let cwd = rt.cwd();
    let Ok(changes) = checked(|| published(command, output, succeeded, &|| crate::config::git_branch(&cwd))) else { return };
    for change in changes {
        publish(rt, events, session_id, &change);
    }
    if succeeded {
        let sink = Sink { rt: rt.clone(), events: events.clone(), session_id: session_id.to_string(), cwd };
        look_up(&sink, command, output);
    }
}

fn publish(rt: &super::Runtime, events: &tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>, session_id: &str, change: &Published) {
    let mut session = rt.session.lock().ok();
    let session = session.as_mut().and_then(|guard| guard.as_mut());
    if change.links_session && session.is_none() {
        return;
    }
    let mut event = change.event();
    event["uuid"] = json!(uuid::Uuid::new_v4().to_string());
    event["session_id"] = json!(session_id);
    if let Err(closed) = events.send(crate::agent::AgentEvent::RawSystem(event)) {
        if let crate::agent::AgentEvent::RawSystem(event) = closed.0 {
            rt.push_task_event(event);
        }
    }
    if let Some(session) = session.filter(|_| change.links_session) {
        let id = session.id.clone();
        session.write_record(json!({
            "type": "pr-link",
            "sessionId": id,
            "prNumber": change.link.number,
            "prUrl": change.link.url,
            "prRepository": change.link.repository,
            "timestamp": crate::transcript::now_iso(),
        }));
    }
}

fn remote_changes(command: &str, output: &str, verb: bool) -> Vec<PrLink> {
    let words = if GIT_WORD.is_match(command) { quotes_replaced(command, |_| "''".to_string()) } else { String::new() };
    if !(PUSH.is_match(&words) || CL_UPLOAD.is_match(&words)) || verb || output.is_empty() || DRY_RUN.is_match(&push_args(command)) {
        return Vec::new();
    }
    let mut printed: Vec<(usize, &str)> = [&*GERRIT_REMOTE, &*GITLAB_REMOTE]
        .into_iter()
        .flat_map(|pattern| pattern.captures_all(output))
        .filter_map(|groups| {
            let (at, _) = groups.first().copied().flatten()?;
            let (start, end) = groups.get(1).copied().flatten()?;
            Some((at, &output[start..end]))
        })
        .collect();
    printed.sort_by_key(|(at, _)| *at);
    let mut links: Vec<PrLink> = Vec::new();
    for link in printed.into_iter().filter_map(|(_, url)| pr_link(url)) {
        links.retain(|seen| seen.url != link.url);
        links.push(link);
    }
    let skip = links.len().saturating_sub(10);
    links.into_iter().skip(skip).collect()
}

#[derive(Debug, PartialEq)]
enum Lookup {
    Change { action: &'static str, reference: String, repository: Option<String> },
    Pushed { branch: Option<String> },
}

fn lookups(command: &str, output: &str) -> Vec<Lookup> {
    let tool = GH_OR_GLAB.is_match(command);
    let gh = GH_VERBS.iter().find(|(verb, _)| tool && verb.is_match(command)).map(|(_, action)| *action);
    let glab = GLAB_VERBS.iter().find(|(verb, _)| tool && verb.is_match(command)).map(|(_, action)| *action);
    let verb = gh.is_some() || glab.is_some();
    let mut found = Vec::new();
    if gh != Some("created") && glab != Some("created") {
        let last = last_verb_action(command);
        let refused = last.is_some_and(|action| gh_refused(action, output));
        if let Some(action) = last.filter(|_| !output.is_empty() && !refused) {
            if last_pr_link(output).is_none() && (glab.is_none() || gh.is_some()) {
                let line = CHECK_LINE.find_from(output, 0).map(|(start, end)| &output[start..end]);
                if let Some(caps) = line.and_then(|line| PR_MENTION.captures(line)) {
                    if let Some(number) = caps.get(2) {
                        found.push(Lookup::Change { action, reference: number.as_str().to_string(), repository: caps.get(1).map(|repo| repo.as_str().to_string()) });
                    }
                }
            }
        }
    }
    if let Some(number) = PR_CHECKOUT.captures(command).and_then(|caps| caps.get(1).map(|number| number.as_str().to_string())) {
        found.push(Lookup::Change { action: "checked-out", reference: number, repository: None });
    } else if remote_changes(command, output, verb).is_empty() && PUSH.is_match(command) && !verb {
        let args = push_args(command);
        if !DRY_RUN.is_match(&args) {
            // The refspec's destination, past `refs/heads/`.
            let destination = args.split_whitespace().filter(|word| !word.starts_with('-')).nth(1).and_then(|spec| {
                let at = spec.find(':')?;
                let target = &spec[at + 1..];
                (at > 0 && !target.is_empty()).then(|| target.strip_prefix("refs/heads/").unwrap_or(target).to_string())
            });
            if let Some(branch) = destination.filter(|branch| names_branch(branch)) {
                found.push(Lookup::Pushed { branch: Some(branch) });
            }
            found.push(Lookup::Pushed { branch: None });
        }
    }
    found
}

#[derive(Clone)]
struct Sink {
    rt: std::sync::Arc<super::Runtime>,
    events: tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>,
    session_id: String,
    cwd: std::path::PathBuf,
}

static IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SETTLED: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

fn track(lookup: impl Future<Output = ()> + Send + 'static) {
    struct Counted;
    impl Drop for Counted {
        fn drop(&mut self) {
            if IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                SETTLED.notify_waiters();
            }
        }
    }
    IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let counted = Counted;
    tokio::spawn(async move {
        let _counted = counted;
        lookup.await;
    });
}

pub(crate) async fn settle_lookups() -> bool {
    if IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        return false;
    }
    let settled = async {
        loop {
            let notified = SETTLED.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    };
    let _ = tokio::time::timeout(std::time::Duration::from_millis(2000), settled).await;
    true
}

static PENDING_BRANCHES: std::sync::Mutex<Vec<(std::path::PathBuf, String, u32)>> = std::sync::Mutex::new(Vec::new());

fn note_pushed(cwd: &std::path::Path, branch: &str, found: bool) {
    let mut pending = PENDING_BRANCHES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    pending.retain(|(dir, pushed, _)| !(dir == cwd && pushed == branch));
    if found || crate::config::essential_traffic_only() {
        return;
    }
    if pending.len() >= 8 {
        pending.remove(0);
    }
    pending.push((cwd.to_path_buf(), branch.to_string(), 0));
}

async fn view(sink: &Sink, action: &'static str, reference: Option<&str>, repository: Option<&str>) -> bool {
    if crate::config::essential_traffic_only() || repository.is_some_and(|repository| !OWNER_REPO.is_match(repository)) {
        return false;
    }
    let Ok(reference) = checked(|| reference.filter(|reference| !reference.is_empty() && !reference.starts_with('-') && !URL_SCHEME.is_match(reference))) else {
        return false;
    };
    let mut args = vec!["pr", "view"];
    args.extend(reference);
    if let Some(repository) = repository {
        args.extend(["--repo", repository]);
    }
    args.extend(["--json", "url"]);
    let isolated = crate::config::growthbook_safe_gate("bot_protected_tengu_crystalline_wren", true);
    let mut command = crate::platform::command_async("gh");
    command.args(&args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    if isolated {
        let root = crate::bash_guards::worktree::paths::git_root(&sink.cwd.to_string_lossy());
        if root.is_none() && repository.is_none() {
            return false;
        }
        command.current_dir(root.map_or_else(|| sink.cwd.clone(), std::path::PathBuf::from));
        let count = crate::runtime_env::var("GIT_CONFIG_COUNT").ok().and_then(|count| count.parse::<usize>().ok()).unwrap_or(0);
        command.env("GIT_CONFIG_COUNT", (count + 1).to_string()).env(format!("GIT_CONFIG_KEY_{count}"), "safe.bareRepository").env(format!("GIT_CONFIG_VALUE_{count}"), "explicit");
        #[cfg(unix)]
        command.process_group(0);
    } else {
        command.current_dir(&sink.cwd);
    }
    let Ok(Ok(out)) = tokio::time::timeout(std::time::Duration::from_secs(5), command.output()).await else { return false };
    if !out.status.success() {
        return false;
    }
    let url = serde_json::from_slice::<Value>(&out.stdout).ok().and_then(|value| value.get("url")?.as_str().map(str::to_string));
    let Some(link) = url.as_deref().filter(|url| !url.is_empty()).and_then(pr_link) else { return false };
    if linkable(&link.url) {
        publish(&sink.rt, &sink.events, &sink.session_id, &Published { link, action, branch: None, links_session: true });
    }
    true
}

fn look_up(sink: &Sink, command: &str, output: &str) {
    let Ok((again, requests)) = checked(|| (LOOKUP_AGAIN.is_match(command), lookups(command, output))) else { return };
    let retries: Vec<String> = if again {
        let mut pending = PENDING_BRANCHES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.retain(|(dir, _, attempts)| dir != &sink.cwd || *attempts < 5);
        pending.iter_mut().filter(|(dir, _, _)| dir == &sink.cwd).map(|(_, branch, attempts)| {
            *attempts += 1;
            branch.clone()
        }).collect()
    } else {
        Vec::new()
    };
    for lookup in requests {
        let sink = sink.clone();
        track(async move {
            match lookup {
                Lookup::Change { action, reference, repository } => {
                    view(&sink, action, Some(&reference), repository.as_deref()).await;
                }
                Lookup::Pushed { branch } => {
                    let found = view(&sink, "pushed", branch.as_deref(), None).await;
                    let branch = branch.or_else(|| crate::config::git_branch(&sink.cwd));
                    if let Some(branch) = branch.filter(|branch| names_branch(branch)) {
                        note_pushed(&sink.cwd, &branch, found);
                    }
                }
            }
        });
    }
    for branch in retries {
        let sink = sink.clone();
        track(async move {
            if view(&sink, "pushed", Some(&branch), None).await {
                note_pushed(&sink.cwd, &branch, true);
            }
        });
    }
}

gated!(GIT_WORD, ["git"], r"\bgit\b");

fn names_branch(reference: &str) -> bool {
    static PR_NUMBER: LazyLock<Re> = LazyLock::new(|| re(r"^#?\d+$", ""));
    reference != "HEAD" && !reference.starts_with('-') && checked(|| !PR_NUMBER.is_match(reference)).unwrap_or(false)
}

pub(crate) fn state_changes(operation: Option<&Value>, command: &str, output: &str, exit_code: i32, cwd: &str) -> Vec<Value> {
    let mut changes: Vec<(&str, Option<String>)> = Vec::new();
    if let Some(commit) = operation.and_then(|operation| operation.get("commit")) {
        changes.push(("commit", commit.get("branch").and_then(Value::as_str).map(str::to_string)));
    }
    let words = if GIT_WORD.is_match(command) { quotes_replaced(command, |_| " ".to_string()) } else { String::new() };
    let pushed = operation.is_some_and(|operation| operation.get("push").is_some());
    if !pushed && exit_code == 0 && PUSH.is_match(&words) && !DRY_RUN.is_match(&push_args(&words)) {
        changes.push(("push", None));
    }
    if pushed {
        let refs = pushed_refs(output);
        let branches: Vec<String> = refs.iter().filter(|reference| names_branch(reference)).cloned().collect();
        if branches.len() < refs.len().max(1) {
            changes.push(("push", None));
        }
        changes.extend(branches.into_iter().map(|branch| ("push", Some(branch))));
    }
    if let Some(done) = merged_or_rebased(command, output).last() {
        changes.push((if *done == "merged" { "merge" } else { "rebase" }, None));
    }
    changes
        .into_iter()
        .map(|(kind, branch)| {
            let mut event = json!({ "type": "system", "subtype": "vcs_state_changed", "kind": kind });
            if let Some(branch) = branch {
                event["branch"] = json!(branch);
            }
            event["cwd"] = json!(cwd);
            event
        })
        .collect()
}

pub(crate) fn report_state(events: &tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>, session_id: &str, operation: Option<&Value>, command: &str, output: &str, exit_code: i32, cwd: &std::path::Path) {
    for mut event in state_changes(operation, command, output, exit_code, &cwd.display().to_string()) {
        event["uuid"] = json!(uuid::Uuid::new_v4().to_string());
        event["session_id"] = json!(session_id);
        let _ = events.send(crate::agent::AgentEvent::RawSystem(event));
    }
}

struct ApiCall {
    method: Option<String>,
    args: Vec<String>,
}

fn gh_api_calls(command: &str) -> Vec<ApiCall> {
    if !GH_API.is_match(command) {
        return Vec::new();
    }
    static ALTERNATIVES: LazyLock<Re> = LazyLock::new(|| re(r"^(?:list|negated_command|redirected_statement)$", ""));
    static HEREDOC_OR: LazyLock<Re> = LazyLock::new(|| re(r"^.*\|\|", ""));
    static HEREDOC_PARTS: LazyLock<Re> = LazyLock::new(|| re(r"^(?:<<-?|heredoc_start|file_redirect|pipeline)$", ""));
    static CONTINUATION_OR_NUL: LazyLock<Re> = LazyLock::new(|| re(r"\\\r?\n|\0", ""));
    static HIDDEN_QUOTE: LazyLock<Re> = LazyLock::new(|| re(r"\0 *\0", ""));
    static SEPARATOR: LazyLock<Re> = LazyLock::new(|| re(r"[\s&|;\n]", ""));
    let root = crate::bash_ast::parser::parse(&command.replace("\r\n", "\n")).root;
    let mut nodes: Vec<crate::bash_ast::N> = root.iter().cloned().collect();
    let mut at = 0;
    while at < nodes.len() {
        let children = nodes[at].children.clone();
        nodes.extend(children);
        at += 1;
    }
    let key = |node: &crate::bash_ast::N| Rc::as_ptr(node) as usize;
    let mut fallible: HashSet<usize> = HashSet::new();
    for node in nodes.iter().rev() {
        if node.ty == "||"
            || node.ty == "test_command"
            || node.ty == "command" && node.children.first().is_some_and(|first| first.text == "test")
            || ALTERNATIVES.is_match(&node.ty) && node.children.iter().any(|child| fallible.contains(&key(child)))
        {
            fallible.insert(key(node));
        }
    }
    let mut conditional: HashSet<usize> = HashSet::new();
    for node in &nodes {
        let mut inside = conditional.contains(&key(node)) || node.ty == "if_statement" || node.ty == "case_statement";
        let heredoc_or = node.ty == "heredoc_redirect" && HEREDOC_OR.is_match(&node.text);
        for child in &node.children {
            inside = inside || heredoc_or && !HEREDOC_PARTS.is_match(&child.ty);
            if inside {
                conditional.insert(key(child));
            }
            inside = inside || ALTERNATIVES.is_match(&node.ty) && fallible.contains(&key(child));
        }
    }
    let parsed = root.is_some()
        && !nodes.iter().any(|node| {
            node.ty == "ERROR"
                || node.ty == "`"
                || node.ty.ends_with("_redirect") && node.children.iter().any(|child| child.ty == "word" && child.text.starts_with('-'))
        });
    let segments: Vec<(Vec<String>, bool)> = if parsed {
        let mut commands: Vec<&crate::bash_ast::N> = nodes.iter().filter(|node| node.ty == "command").collect();
        commands.sort_by_key(|node| node.start);
        commands
            .into_iter()
            .map(|node| (node.children.iter().map(|child| child.text.replace(['"', '\''], "")).collect(), conditional.contains(&key(node))))
            .collect()
    } else {
        let flat = CONTINUATION_OR_NUL.replace_all(command, " ");
        let hidden = quotes_replaced(&flat, |len| format!("\0{}\0", " ".repeat(len.saturating_sub(2))));
        let mut shown = String::with_capacity(hidden.len());
        let mut last = 0;
        for (start, end) in HIDDEN_QUOTE.find_all(&hidden) {
            shown.push_str(&hidden[last..start]);
            let inner = flat.get(start + 1..end - 1).unwrap_or_default();
            shown.push_str(if SEPARATOR.is_match(inner) { " " } else { inner });
            last = end;
        }
        shown.push_str(&hidden[last..]);
        split_js(&SEGMENT_END, &shown).into_iter().map(|segment| (split_js(&WHITESPACE, segment).into_iter().map(str::to_string).collect(), true)).collect()
    };
    static GH_TAIL: LazyLock<Re> = LazyLock::new(|| re(r"\bgh$", ""));
    static METHOD_FLAG: LazyLock<Re> = LazyLock::new(|| re(r"^(?:-X|--method(?:=|$))", ""));
    static METHOD_PREFIX: LazyLock<Re> = LazyLock::new(|| re(r"^(?:-X|--method)=?", ""));
    static BODY_FLAG: LazyLock<Re> = LazyLock::new(|| re(r"^(?:-[fF]|--(?:field|raw-field|input)(?:=|$))", ""));
    let mut first = true;
    let mut calls = Vec::new();
    for (words, is_conditional) in segments {
        let Some(api) = words.iter().enumerate().position(|(at, word)| word == "api" && at > 0 && GH_TAIL.is_match(&words[at - 1])) else { continue };
        if is_conditional && !first {
            continue;
        }
        first = false;
        let args: Vec<String> = words[api + 1..].to_vec();
        let method = match args.iter().rposition(|word| METHOD_FLAG.is_match(word)) {
            None => Some(if args.iter().any(|word| BODY_FLAG.is_match(word)) { "POST" } else { "GET" }.to_string()),
            Some(flag) => {
                let inline = METHOD_PREFIX.find_from(&args[flag], 0).map_or(args[flag].as_str(), |(_, end)| &args[flag][end..]);
                (if inline.is_empty() { args.get(flag + 1).map(String::as_str) } else { Some(inline) }).map(str::to_uppercase)
            }
        };
        calls.push(ApiCall { method, args });
    }
    calls
}

fn quotes_replaced(text: &str, with: impl Fn(usize) -> String) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let (mut copied, mut open_double_from, mut at) = (0, 0, 0);
    while let Some(offset) = bytes[at..].iter().position(|byte| matches!(byte, b'"' | b'\'')) {
        let start = at + offset;
        at = start + 1;
        let mut close = None;
        if bytes[start] == b'\'' {
            close = bytes[start + 1..].iter().position(|byte| *byte == b'\'').map(|offset| start + 1 + offset);
        } else if start >= open_double_from {
            let mut i = start + 1;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] != b'\\' {
                    i += 1;
                    continue;
                }
                match text[i + 1..].chars().next() {
                    None | Some('\n' | '\r' | '\u{2028}' | '\u{2029}') => break,
                    Some(next) => i += 1 + next.len_utf8(),
                }
            }
            if i < bytes.len() && bytes[i] == b'"' {
                close = Some(i);
            } else {
                open_double_from = i;
            }
        }
        if let Some(close) = close {
            out.push_str(&text[copied..start]);
            out.push_str(&with(close + 1 - start));
            copied = close + 1;
            at = copied;
        }
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_commit_records_its_sha_kind_and_branch() {
        let output = "[main 1a2b3c4] Fix the parser\n 1 file changed, 2 insertions(+)";
        assert_eq!(classify("git commit -m 'Fix the parser'", output), Some(json!({"commit": {"sha": "1a2b3c4", "kind": "committed", "branch": "main"}})));
        assert_eq!(classify("git commit --amend --no-edit", "[detached HEAD 9f9f9f9] x"), Some(json!({"commit": {"sha": "9f9f9f9", "kind": "amended"}})));
        assert_eq!(classify("git -C repo cherry-pick abc", "[feature/x (root-commit) deadbeef] y"), Some(json!({"commit": {"sha": "deadbeef", "kind": "cherry-picked", "branch": "feature/x"}})));
        assert_eq!(classify("git commit -m x", "nothing to commit, working tree clean"), None);
    }

    #[test]
    fn a_push_records_the_branch_git_listed_and_a_dry_run_records_nothing() {
        let output = "To github.com:o/r.git\n   1234567..89abcde  feature -> feature\n";
        assert_eq!(classify("git push origin feature", output), Some(json!({"push": {"branch": "feature"}})));
        let new_branch = "remote: Create a pull request\nTo https://github.com/o/r\n * [new branch]      HEAD -> topic\n";
        assert_eq!(classify("git push -u origin HEAD:topic", new_branch), Some(json!({"push": {"branch": "topic"}})));
        assert_eq!(classify("git push --dry-run origin feature", output), None);
    }

    #[test]
    fn a_merge_or_rebase_records_the_branch_it_took_in() {
        assert_eq!(classify("git merge --no-ff -m 'msg' feature", "Merge made by the 'ort' strategy."), Some(json!({"branch": {"ref": "feature", "action": "merged"}})));
        assert_eq!(classify("git rebase origin/main", "Successfully rebased and updated refs/heads/x."), Some(json!({"branch": {"ref": "origin/main", "action": "rebased"}})));
        assert_eq!(classify("git merge $BRANCH", "Fast-forward"), None);
        assert_eq!(classify("git merge-base a b", "Fast-forward"), None);
    }

    #[test]
    fn a_commit_push_or_merge_reports_the_repository_change() {
        let changes = |command: &str, output: &str, code: i32| {
            state_changes(classify(command, output).as_ref(), command, output, code, "/w")
                .into_iter()
                .map(|event| {
                    assert_eq!((event["type"].as_str(), event["subtype"].as_str(), event["cwd"].as_str()), (Some("system"), Some("vcs_state_changed"), Some("/w")));
                    (event["kind"].as_str().unwrap().to_string(), event.get("branch").and_then(Value::as_str).map(str::to_string))
                })
                .collect::<Vec<_>>()
        };
        let kind = |kind: &str, branch: Option<&str>| (kind.to_string(), branch.map(str::to_string));
        assert_eq!(changes("git commit -m x", "[main 1a2b3c4] x", 0), vec![kind("commit", Some("main"))]);
        let pushed = "To github.com:o/r.git\n   1234567..89abcde  feature -> feature\n   1234567..89abcde  HEAD -> 12\n";
        assert_eq!(changes("git push origin feature 'HEAD:12'", pushed, 0), vec![kind("push", None), kind("push", Some("feature"))]);
        assert_eq!(changes("git push", "Everything up-to-date", 0), vec![kind("push", None)]);
        assert!(changes("git push --dry-run", "", 0).is_empty());
        assert!(changes("git push", "rejected", 1).is_empty());
        assert_eq!(changes("git rebase main && git merge feature", "Successfully rebased\nFast-forward", 0), vec![kind("rebase", None)]);
        assert!(changes("git status", "On branch main", 0).is_empty());
    }

    #[test]
    fn a_glab_merge_request_records_its_number_url_and_action() {
        let url = "https://gitlab.com/group/sub/project/-/merge_requests/42";
        let created = format!("Creating merge request for topic into main in group/sub/project\n\n!42 Title (topic)\n {url}\n");
        assert_eq!(classify("glab mr create --fill", &created), Some(json!({"pr": {"number": 42, "url": url, "action": "created"}})));
        for (verb, action) in [("merge 42", "merged"), ("note 42 -m hi", "commented"), ("close 42", "closed"), ("reopen 42", "reopened"), ("update 42 --title t", "edited"), ("update 42 --ready", "ready"), ("update 42 --draft", "draft")] {
            assert_eq!(classify(&format!("glab mr {verb}"), url), Some(json!({"pr": {"number": 42, "url": url, "action": action}})), "{verb}");
        }
        assert_eq!(classify("glab mr merge 42", "Merged!"), None);
    }

    #[test]
    fn a_gh_pull_request_records_its_number_and_whether_gh_changed_it() {
        let url = "https://github.com/o/r/pull/7";
        assert_eq!(classify("gh pr create --title 'a b' --body x", &format!("{url}\n")), Some(json!({"pr": {"number": 7, "url": url, "action": "created"}})));
        assert_eq!(classify("gh pr merge 7 --squash --auto", "✓ Pull request o/r#7 will be automatically merged"), Some(json!({"pr": {"number": 7, "action": "auto-merge-enabled"}})));
        assert_eq!(
            classify("gh pr merge 7", "! Pull request o/r#7 (Title) was already merged"),
            Some(json!({"pr": {"number": 7, "action": "merged", "changed": false}}))
        );
        assert_eq!(classify("gh pr ready 7 --undo", "✓ Pull request o/r#7 is converted to \"draft\""), Some(json!({"pr": {"number": 7, "action": "draft"}})));
        assert_eq!(classify("gh pr merge 7", "X Pull request o/r#7 is not mergeable"), None);
        assert_eq!(classify("gh pr merge 7 --body '--auto'", url), Some(json!({"pr": {"number": 7, "url": url, "action": "merged"}})));
    }

    #[test]
    fn a_gh_api_merge_or_create_records_the_pull_request() {
        assert_eq!(classify("gh api -X PUT repos/o/r/pulls/12/merge", "{\"sha\":\"abc\",\"merged\":true,\"message\":\"Pull Request successfully merged\"}"), Some(json!({"pr": {"number": 12, "action": "merged"}})));
        let created = "{\n  \"html_url\": \"https://github.com/o/r/pull/13\",\n  \"number\": 13\n}";
        assert_eq!(classify("gh api repos/o/r/pulls -f title=x -f head=b -f base=main", created), Some(json!({"pr": {"number": 13, "url": "https://github.com/o/r/pull/13", "action": "created"}})));
        assert_eq!(classify("gh api repos/o/r/pulls", created), None);
    }

    #[test]
    fn a_command_doing_several_things_records_each_in_order() {
        let output = "[topic abc1234] Change\nTo github.com:o/r.git\n * [new branch]      topic -> topic\nhttps://github.com/o/r/pull/9\n";
        let got = classify("git commit -am Change && git push -u origin topic && gh pr create --fill", output).unwrap();
        assert_eq!(got, json!({"commit": {"sha": "abc1234", "kind": "committed", "branch": "topic"}, "push": {"branch": "topic"}, "pr": {"number": 9, "url": "https://github.com/o/r/pull/9", "action": "created"}}));
        assert_eq!(got.as_object().unwrap().keys().collect::<Vec<_>>(), ["commit", "push", "pr"]);
    }

    fn linked(command: &str, output: &str) -> Vec<Published> {
        published(command, output, true, &|| Some("main".to_string()))
    }

    #[test]
    fn a_pull_request_opened_through_gh_api_with_input_is_linked() {
        let output = "{\n  \"html_url\": \"https://github.com/o/r/pull/42\",\n  \"number\": 42\n}";
        let found = linked("gh api \\\n  'repos/o/r/pulls' \\\n  --input body.json", output);
        assert_eq!(found.len(), 1);
        assert!(found[0].links_session);
        assert_eq!((found[0].link.number, found[0].link.url.as_str(), found[0].link.repository.as_str()), (42, "https://github.com/o/r/pull/42", "o/r"));
        let event = found[0].event();
        assert_eq!(
            event,
            json!({"type": "system", "subtype": "code_change_published", "provider": "github", "url": "https://github.com/o/r/pull/42", "repo": "o/r", "identifier": "42", "action": "created"})
        );
        assert_eq!(event.as_object().unwrap().keys().collect::<Vec<_>>(), ["type", "subtype", "provider", "url", "repo", "identifier", "action"]);
        assert!(linked("gh api repos/o/r/pulls/42", output).is_empty());
        assert!(linked("gh pr view 42", "https://github.com/o/r/pull/42").is_empty());
    }

    #[test]
    fn a_created_pull_request_is_announced_with_the_branch_it_came_from() {
        let url = "https://github.com/o/r/pull/7\n";
        let made = linked("gh pr create --fill --head 'me:topic/x'", url);
        assert_eq!((made.len(), made[0].action, made[0].branch.as_deref()), (1, "created", Some("topic/x")));
        assert_eq!(made[0].event()["branch"], json!("topic/x"));
        assert_eq!(linked("gh pr create --fill", url)[0].branch.as_deref(), Some("main"));
        let odd = published("gh pr create --fill", url, true, &|| Some("a..b".to_string()));
        assert_eq!(odd[0].event().get("branch"), None);
        let glab = linked("glab mr create -s feat --fill", "https://gitlab.com/g/sub/p/-/merge_requests/3\n");
        assert_eq!((glab[0].event()["provider"].clone(), glab[0].branch.as_deref()), (json!("gitlab"), Some("feat")));
        let both = linked("gh pr create --fill && gh pr create --fill -B next", "https://github.com/o/r/pull/7\nhttps://github.com/o/r/pull/8\n");
        assert_eq!(both.iter().map(|change| (change.link.number, change.links_session)).collect::<Vec<_>>(), [(7, false), (8, true)]);
    }

    #[test]
    fn only_a_forge_shaped_change_is_linked_and_other_verbs_link_without_a_branch() {
        assert!(linked("gh pr create --fill", "https://github.com/../x/pull/3\n").is_empty());
        assert!(linked("gh pr create --fill", "https://bad_host.example/o/r/pull/3\n").is_empty());
        let merged = linked("gh pr merge 9 --squash", "✓ Merged https://ghe.example.com:8443/o/r/pull/9\n");
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].event(),
            json!({"type": "system", "subtype": "code_change_published", "provider": "github-enterprise", "url": "https://ghe.example.com:8443/o/r/pull/9", "repo": "o/r", "identifier": "9", "action": "merged"})
        );
        assert_eq!(linked("gh pr comment 4 -b hi", "https://bitbucket.org/o/r/pull-requests/4")[0].event()["provider"], json!("bitbucket"));
        assert!(linked("gh pr merge 9", "X Pull request o/r#9 is not mergeable\nhttps://github.com/o/r/pull/9").is_empty());
    }

    #[test]
    fn a_change_a_push_printed_is_announced_as_pushed() {
        let gerrit = "remote: Processing changes: new: 1\nremote:   https://chromium-review.googlesource.com/c/chromium/src/+/12345 Fix [NEW]\n";
        let changes = linked("git push origin HEAD:refs/for/main", gerrit);
        assert_eq!(changes.len(), 1);
        assert!(changes[0].links_session);
        assert_eq!(
            changes[0].event(),
            json!({"type": "system", "subtype": "code_change_published", "provider": "gerrit", "url": "https://chromium-review.googlesource.com/c/chromium/src/+/12345", "repo": "chromium/src", "identifier": "12345", "action": "pushed", "branch": "main"})
        );
        let gitlab = "remote: View merge request for topic:\nremote:   https://gitlab.com/g/p/-/merge_requests/7\nremote: View merge request for other:\nremote:   https://gitlab.com/g/p/-/merge_requests/8\n";
        let changes = linked("git push -u origin topic", gitlab);
        assert_eq!(changes.iter().map(|change| (change.link.number, change.links_session, change.branch.clone())).collect::<Vec<_>>(), vec![(7, false, None), (8, true, None)]);
        assert!(linked("git push --dry-run origin topic", gitlab).is_empty());
        assert!(lookups("git push -u origin topic", gitlab).is_empty());
    }

    #[test]
    fn what_a_command_did_not_print_is_looked_up_with_gh_pr_view() {
        assert_eq!(
            lookups("gh pr merge 12 --squash", "✓ Squashed and merged pull request o/r#12 (Title)\n"),
            vec![Lookup::Change { action: "merged", reference: "12".into(), repository: Some("o/r".into()) }]
        );
        assert!(lookups("gh pr merge 12", "✓ Merged https://github.com/o/r/pull/12\n").is_empty());
        assert!(lookups("gh pr merge 12", "X Pull request o/r#12 is not mergeable\n✓ x pull request #12").is_empty());
        assert_eq!(lookups("gh pr checkout 31 && make", "Switched to branch 'fix'\n"), vec![Lookup::Change { action: "checked-out", reference: "31".into(), repository: None }]);
        assert_eq!(
            lookups("git push origin HEAD:refs/heads/feature", "To github.com:o/r.git\n"),
            vec![Lookup::Pushed { branch: Some("feature".into()) }, Lookup::Pushed { branch: None }]
        );
        assert_eq!(lookups("git push", ""), vec![Lookup::Pushed { branch: None }]);
        assert!(lookups("git push --dry-run origin a:b", "").is_empty());
        assert!(lookups("git push && gh pr create --fill", "").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_print_run_waits_at_most_two_seconds_for_its_lookups() {
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        track(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let _ = done.send(());
        });
        let start = tokio::time::Instant::now();
        assert!(settle_lookups().await);
        assert!(start.elapsed() < std::time::Duration::from_millis(2000));
        assert!(finished.await.is_ok());

        let (hold, held) = tokio::sync::oneshot::channel::<()>();
        track(async move {
            let _ = held.await;
        });
        let start = tokio::time::Instant::now();
        assert!(settle_lookups().await);
        let waited = start.elapsed();
        assert!(waited >= std::time::Duration::from_millis(2000) && waited < std::time::Duration::from_millis(2100), "{waited:?}");
        drop(hold);
    }

    #[test]
    fn gated_patterns_answer_as_their_patterns() {
        let texts = [
            "", "ls -la", "git status", "git commit -m x", "git -c a=b -C repo commit --amend", "git cherry-pick abc",
            "git push origin HEAD:topic", "git merge --no-ff feature", "git merge-base a b", "git rebase origin/main",
            "git cl upload", "gh pr create --head x", "gh  pr merge 12 --auto", "gh pr ready 3", "gh pr checkout 42",
            "gh api repos/o/r/pulls -f title=x", "glab mr create -s topic", "glab mr update 3 --ready", "glab mr note 9",
            "curl -X POST https://h/o/r/pulls", "GIT COMMIT", "Gh Pr Create", "echo gh; git push", "x=ghost; pushd .",
            "gitlab-push --commit", "ghpr create", "echo 'gh pr close 4' && glab mr reopen 5", "gh pr comment 7 -b x",
            "gh pr edit 3", "gh pr reopen 3", "glab mr merge 2", "glab mr close 2",
        ];
        let mut gated: Vec<&Gated> = vec![
            &COMMIT, &CHERRY_PICK, &PUSH, &MERGE, &REBASE, &GH_OR_GLAB, &GH_WORD, &GH_API, &CURL, &PR_CHECKOUT,
            &CL_UPLOAD, &LOOKUP_AGAIN, &MERGE_OR_READY, &GH_CREATE, &GLAB_CREATE, &GIT_WORD,
        ];
        gated.extend(GH_VERBS.iter().chain(GLAB_VERBS.iter()).map(|(verb, _)| verb));
        for pattern in gated {
            for text in texts {
                assert_eq!(pattern.is_match(text), pattern.pattern.is_match(text), "{:?} on {text:?}", pattern.needles);
                assert_eq!(pattern.find_all(text), pattern.pattern.find_all(text), "{:?} on {text:?}", pattern.needles);
            }
        }
    }
}
