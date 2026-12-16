use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::LazyLock;

use ratatui::style::{Modifier, Style};
use serde_json::Value;

use crate::bash_ast::jsre::{re, Re};

pub(super) type Object = Vec<(String, Style)>;

#[derive(Default)]
pub(super) struct GitClauses {
    commits: Vec<(String, String)>,
    pushes: Vec<String>,
    branches: Vec<(String, String)>,
    prs: Vec<Pr>,
    pub(super) commands: usize,
}

#[derive(Clone)]
struct Pr {
    number: u64,
    url: Option<String>,
    action: String,
}

#[derive(Default)]
struct Shown {
    commit: Option<(String, String)>,
    push: Option<String>,
    branch: Option<(String, String)>,
    pr: Option<Pr>,
}

type Judged = HashMap<(String, u64, usize), Rc<Shown>>;

const JUDGED_KEPT: usize = 2048;

thread_local! {
    static JUDGED: RefCell<Judged> = RefCell::new(HashMap::new());
}

fn judge(command: &str, stdout: &str, stderr: &str) -> Rc<Shown> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    stdout.hash(&mut hasher);
    stderr.hash(&mut hasher);
    let key = (command.to_string(), hasher.finish(), stdout.len() + stderr.len());
    if let Some(shown) = JUDGED.with(|judged| judged.borrow().get(&key).cloned()) {
        return shown;
    }
    let shown = Rc::new(classified(command, stdout, stderr));
    JUDGED.with(|judged| {
        let mut judged = judged.borrow_mut();
        if judged.len() >= JUDGED_KEPT {
            judged.clear();
        }
        judged.insert(key, shown.clone());
    });
    shown
}

fn classified(command: &str, stdout: &str, stderr: &str) -> Shown {
    let Some(found) = crate::tools::git_operation::classify(command, &format!("{stdout}\n{stderr}")) else {
        return Shown::default();
    };
    let field = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    Shown {
        commit: found.get("commit").and_then(|commit| Some((field(commit, "kind")?, field(commit, "sha")?))),
        push: found.get("push").and_then(|push| field(push, "branch")),
        branch: found.get("branch").and_then(|branch| Some((field(branch, "action")?, field(branch, "ref")?))),
        pr: found.get("pr").filter(|pr| pr.get("changed") != Some(&Value::Bool(false))).and_then(|pr| {
            Some(Pr { number: pr.get("number")?.as_u64()?, url: field(pr, "url"), action: field(pr, "action")? })
        }),
    }
}

impl GitClauses {
    pub(super) fn push(&mut self, command: &str, result: &Value) {
        let text = |key: &str| result.get(key).and_then(Value::as_str).unwrap_or_default();
        let (stdout, stderr) = (text("stdout"), text("stderr"));
        if stdout.is_empty() && stderr.is_empty() {
            return;
        }
        // `classify` judges nothing without one of these words in the
        // command (`git_operation.rs`'s first test); such a command is not
        // worth a key.
        if !command.contains("git") && !command.contains("gh") && !command.contains("glab") {
            return;
        }
        let shown = judge(command, stdout, stderr);
        let any = shown.commit.is_some() || shown.push.is_some() || shown.branch.is_some() || shown.pr.is_some();
        self.commits.extend(shown.commit.clone());
        self.pushes.extend(shown.push.clone());
        self.branches.extend(shown.branch.clone());
        self.prs.extend(shown.pr.clone());
        if any {
            self.commands += 1;
        }
    }

    pub(super) fn clauses(&self) -> Vec<(&'static str, Object)> {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut clauses = Vec::new();
        for (kind, verb) in [("committed", "committed"), ("amended", "amended commit"), ("cherry-picked", "cherry-picked")] {
            let shas: Vec<&str> = self.commits.iter().filter(|(of, _)| of == kind).map(|(_, sha)| sha.as_str()).collect();
            if !shas.is_empty() {
                clauses.push((verb, vec![(shas.join(", "), bold)]));
            }
        }
        if !self.pushes.is_empty() {
            let mut branches: Vec<&str> = Vec::new();
            for branch in &self.pushes {
                if !branches.contains(&branch.as_str()) {
                    branches.push(branch);
                }
            }
            clauses.push(("pushed to", vec![(branches.join(", "), bold)]));
        }
        for (action, reference) in &self.branches {
            let verb = match action.as_str() {
                "merged" => "merged",
                "rebased" => "rebased onto",
                _ => continue,
            };
            clauses.push((verb, vec![(reference.clone(), bold)]));
        }
        for pr in &self.prs {
            let Some(verb) = pr_verb(&pr.action) else { continue };
            clauses.push((verb, pr_object(pr)));
        }
        clauses
    }
}

fn pr_verb(action: &str) -> Option<&'static str> {
    Some(match action {
        "created" => "created",
        "edited" => "edited",
        "merged" => "merged",
        "commented" => "commented on",
        "closed" => "closed",
        "reopened" => "reopened",
        "ready" => "marked ready",
        "draft" => "marked draft",
        "auto-merge-enabled" => "enabled auto-merge on",
        "auto-merge-disabled" => "disabled auto-merge on",
        _ => return None,
    })
}

fn pr_object(pr: &Pr) -> Object {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let merge_request = pr.url.as_deref().is_some_and(|url| MERGE_REQUEST.is_match(url));
    let (prefix, mark) = if merge_request { ("MR", "!") } else { ("PR", "#") };
    let label = format!("{mark}{}", pr.number);
    let Some(url) = pr.url.as_deref().filter(|url| publishable(url)) else {
        return vec![(format!("{prefix} {label}"), bold)];
    };
    let mut style = bold;
    if super::pr_status::link_supported() {
        let target = if merge_request {
            url.to_string()
        } else {
            let template = crate::config::setting_by_source("prUrlTemplate").last().and_then(|(_, value)| value.as_str().map(str::to_string));
            super::pr_status::templated(url, template.as_deref())
        };
        style = style.add_modifier(Modifier::UNDERLINED);
        if let Some(id) = crate::ansi::register_link(&target) {
            style = style.patch(crate::ansi::link_style(id));
        }
    }
    vec![(prefix.to_string(), Style::default()), (" ".to_string(), Style::default()), (label, style)]
}

static MERGE_REQUEST: LazyLock<Re> = LazyLock::new(|| re(r"\/-\/merge_requests\/\d", ""));

const SEGMENT: &str = r"(?!\.{1,2}(?:/|$))[A-Za-z0-9_.][\w.-]*";
const HOST: &str = r"[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?)*";

static REQUEST_PAGE: LazyLock<Re> = LazyLock::new(|| {
    re(
        &format!(
            r"^https?://{HOST}(?::\d{{1,5}})?/(?:{SEGMENT}/{SEGMENT}/(?:pull|pull-requests|cr)|projects/{SEGMENT}/repos/{SEGMENT}/pull-requests|(?:{SEGMENT}/)+{SEGMENT}/-/merge_requests)/\d+$"
        ),
        "",
    )
});

static GERRIT_CHANGE: LazyLock<Re> =
    LazyLock::new(|| re(&format!(r"^https://[a-z0-9-]+-review\.googlesource\.com/c/(?:{SEGMENT}/)*{SEGMENT}/\+/\d{{1,9}}$"), ""));

fn publishable(url: &str) -> bool {
    url.encode_utf16().count() <= 2048 && (REQUEST_PAGE.is_match(url) || GERRIT_CHANGE.is_match(url))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn words(clauses: &[(&str, Object)]) -> Vec<String> {
        clauses
            .iter()
            .map(|(verb, object)| format!("{verb} {}", object.iter().map(|(text, _)| text.as_str()).collect::<String>()))
            .collect()
    }

    #[test]
    fn glab_merge_requests_read_as_mr_bang_n_and_leave_the_shell_count() {
        let mut git = GitClauses::default();
        git.push(
            "glab mr create --fill",
            &json!({"stdout": "Creating merge request for fix into main\n\nhttps://gitlab.com/acme/app/-/merge_requests/42\n", "stderr": ""}),
        );
        git.push("glab mr merge 42", &json!({"stdout": "", "stderr": "✓ Merged https://gitlab.com/acme/app/-/merge_requests/42"}));
        git.push("glab mr update 42 --ready", &json!({"stdout": "https://gitlab.com/acme/app/-/merge_requests/42\n", "stderr": ""}));
        git.push("ls", &json!({"stdout": "a\nb\n", "stderr": ""}));
        assert_eq!(git.commands, 3);
        let clauses = git.clauses();
        assert_eq!(words(&clauses), ["created MR !42", "merged MR !42", "marked ready MR !42"]);
        let (_, object) = &clauses[0];
        assert!(object[2].1.add_modifier.contains(Modifier::BOLD));
        assert!(object[0].1.add_modifier.is_empty(), "the MR prefix is not bold");
    }

    #[test]
    fn commits_pushes_and_merges_come_before_requests_and_unlinked_requests_are_bold() {
        let mut git = GitClauses::default();
        git.push("git commit -m 'x'", &json!({"stdout": "[main 1a2b3c4] x\n 1 file changed\n", "stderr": ""}));
        git.push("git commit --amend --no-edit", &json!({"stdout": "[main 5d6e7f8] x\n", "stderr": ""}));
        git.push(
            "git push origin main",
            &json!({"stdout": "", "stderr": "To github.com:acme/app.git\n   1a2b3c4..5d6e7f8  main -> main\n"}),
        );
        git.push(
            "git push origin main",
            &json!({"stdout": "", "stderr": "To github.com:acme/app.git\n   5d6e7f8..9a9a9a9  main -> main\n"}),
        );
        git.push("git merge feature", &json!({"stdout": "Updating 1..2\nFast-forward\n", "stderr": ""}));
        git.push("gh pr create --fill", &json!({"stdout": "https://example.com/org/team/app/pull/7\n", "stderr": ""}));
        assert_eq!(
            words(&git.clauses()),
            ["committed 1a2b3c4", "amended commit 5d6e7f8", "pushed to main", "merged feature", "created PR #7"]
        );
        let clauses = git.clauses();
        let (_, request) = clauses.last().expect("a request clause");
        assert_eq!(request.len(), 1, "a URL Gan refuses is not linked");
        assert!(request[0].1.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn a_request_already_in_that_state_or_a_silent_command_shows_nothing() {
        let mut git = GitClauses::default();
        git.push("gh pr merge 9", &json!({"stdout": "! Pull request acme/app#9 was already merged\n", "stderr": ""}));
        git.push("git commit -m x", &json!({"stdout": "", "stderr": ""}));
        assert_eq!(git.commands, 0);
        assert!(git.clauses().is_empty());
    }

    #[test]
    fn a_fullscreen_row_leads_with_git_and_counts_only_the_other_commands() {
        let mut git = GitClauses::default();
        git.push(
            "glab mr create --fill",
            &json!({"stdout": "https://gitlab.com/acme/app/-/merge_requests/7\n", "stderr": ""}),
        );
        let mut acc = super::super::fold::FoldAcc::default();
        for command in ["glab mr create --fill", "make", "npm test"] {
            acc.push(super::super::fold_call("Bash", &json!({"command": command}), true).expect("folds in fullscreen"));
        }
        let theme = super::super::markdown::Theme::for_name("dark");
        let clock = super::super::group_clock::GroupClock::default();
        let lines = super::super::collapsed_tools_line(&acc, 0, false, false, 0, 0, 0, None, None, &clock, &git, true, true, &theme, 120);
        let text: String = lines[0].spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text.trim(), "Created MR !7, ran 2 shell commands");
    }
}
