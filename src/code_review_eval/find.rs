use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::format::{count, dedupe, first_line, json_pretty, words};
use super::git::{git, git_args, literal, GitOpts};
use super::place::{read_set_file, Place, SetFile};
use super::schema::{read_cases, Case, CASES_FILE, SHA};
use super::show::positive_whole;
use super::{refused, Fault, Outcome};

static MERGE_SUBJECT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(Merge (pull request|branch) |Merged in )").expect("merge subject"));
const FIX_WORDS: &str = "(^|[^a-z0-9])(reverts?|(bug|hot)?fix(es|ed|ing)?|bugs?|regressions?|incident|inc-?[0-9]+)([^a-z0-9]|$)";
static FIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("(?im){FIX_WORDS}")).expect("fix words"));
const LOCKFILES: &str = r"(^|/)(changelog(\.md)?|go\.sum)$|(\.lock|-lock\.(json|yaml))$";
static LOCKFILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("(?i){LOCKFILES}")).expect("lockfiles"));
static NOT_PRODUCT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        "(?i){}",
        [
            r"(^|/)(tests?|__tests__|specs?|e2e[\w-]*|docs?|\.github)/",
            r"(^|/)test_[^/]+$|[._-](test|spec)\.\w+$|\.md$",
            r"(^|/)(package\.json|pyproject\.toml|requirements[^/]*\.txt|go\.mod|Cargo\.toml|Gemfile|pom\.xml)$",
            LOCKFILES,
        ]
        .join("|")
    ))
    .expect("not product code")
});
const EVIDENCE: [&str; 6] = ["reverted", "named with lines", "changed_lines", "named", "next_to_lines", "not_product_code"];
const QUOTE_OFF: [&str; 2] = ["-c", "core.quotePath=false"];
const DIFF_OPTS: [&str; 7] = ["--no-ext-diff", "--no-textconv", "--no-color", "--unified=0", "--inter-hunk-context=0", "--src-prefix=a/", "--dst-prefix=b/"];
const DAY_MS: f64 = 86_400_000.0;
const LOG_LIMIT: usize = 200_000;
const MERGE_LOG_LIMIT: usize = 1000;
const SAME_PUSH_SECONDS: i64 = 3;
const MAX_DATE_MS: f64 = 8.64e15;
const RECENT_DAYS: f64 = 90.0;
const FIX_LIMIT: usize = 500;
const TRACES: usize = 100;
const NAMES: usize = 50;
const BLAME_FILES: usize = 20;
const BLAME_LINES: usize = 50;
const CONTROL_POOL: usize = 400;
const CONTROL_SCAN: usize = 10_000;
const CONTROL_TRIES: usize = 40;
const LATER_COMMITS: usize = 2000;
const CHANGED_BY: usize = 3;
const CONTROL_FILES: usize = 100;
const DEFAULT_LIMIT: usize = 10;
const DEFAULT_CONTROLS: usize = 5;
const QUIET_DAYS: f64 = 30.0;

#[derive(Clone, Debug)]
pub(crate) struct Commit {
    pub(crate) id: String,
    pub(crate) parents: Vec<String>,
    tree: String,
    seconds: i64,
    committer: String,
    subject: String,
    title: String,
}

pub(crate) struct History {
    repo: PathBuf,
    branch: String,
    main_line: Vec<Commit>,
    position: HashMap<String, usize>,
    by_short_id: HashMap<String, Vec<usize>>,
    by_pull_request: HashMap<u64, Vec<usize>>,
    partial: Option<String>,
    blame_ignore_list: Option<PathBuf>,
    landings: OnceCell<HashMap<String, usize>>,
}

fn fault(message: String, telemetry: &str) -> Fault {
    Fault::new(message, telemetry)
}

fn git_fault(what: &str, stderr: &str) -> Fault {
    let last = stderr.trim().split('\n').next_back().unwrap_or("").to_string();
    let partial = if stderr.contains("promisor") {
        ". This looks like a partial clone, which lacks the contents of some files. Run this in a full clone."
    } else {
        ""
    };
    fault(format!("git could not {what}: {last}{partial}"), "git failed while finding code review eval cases")
}

fn fields(text: &str, n: usize) -> Vec<Vec<String>> {
    let parts: Vec<&str> = text.split('\0').skip(1).collect();
    (0..parts.len() / n).map(|i| parts[i * n..(i + 1) * n].iter().map(|p| p.to_string()).collect()).collect()
}

fn strs(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

pub(crate) fn pr_number(subject: &str) -> Option<u64> {
    static TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\((?:pull request )?#([0-9]+)\)$").expect("pr tail"));
    static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:Merge pull request #|Pull request #|Merged PR )([0-9]+)[: ]").expect("pr head"));
    let found = TAIL.captures(subject).or_else(|| HEAD.captures(subject))?;
    found.get(1)?.as_str().parse().ok()
}

fn fix_like(text: &str) -> bool {
    static TASKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^(\* |- \[ \] ).*").expect("tasks"));
    FIX.is_match(&TASKS.replace_all(text, ""))
}

fn landed_at(commit: &Commit) -> String {
    let ms = (commit.seconds as f64 * 1000.0).min(MAX_DATE_MS);
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

#[derive(Clone, Debug)]
pub(crate) struct Change {
    base: String,
    head: String,
    style: &'static str,
    pr: Option<u64>,
    carries: Vec<u64>,
    subject: String,
    commits: Vec<String>,
    landed_at: String,
    note: Option<String>,
}

impl Change {
    fn value(&self) -> Value {
        json!({
            "base": self.base, "head": self.head, "style": self.style, "pr": self.pr, "carries": self.carries,
            "subject": self.subject, "commits": self.commits, "landed_at": self.landed_at, "note": self.note,
        })
    }
}

type Resolved = Result<Change, String>;

impl History {
    fn read(repo: &Path, reference: &str, shown: &str) -> Result<History, Fault> {
        let limit = format!("--max-count={LOG_LIMIT}");
        let tail = ["--end-of-options", reference, "--"];
        let mut log_args = strs(&["log", "--first-parent", &limit, "--format=%x00%H%x00%P%x00%T%x00%ct%x00%ce%x00%s%x00"]);
        log_args.extend(strs(&tail));
        let mut body_args = strs(&["log", "--first-parent", &limit, "--extended-regexp"]);
        body_args.push(format!("--grep={}", MERGE_SUBJECT.as_str()));
        body_args.push("--format=%x00%H%x00%<(200,trunc)%b".into());
        body_args.extend(strs(&tail));
        let log = git(repo, &log_args, &GitOpts::default());
        let bodies = git(repo, &body_args, &GitOpts::default());
        let shallow = git_args(repo, &["rev-parse", "--is-shallow-repository"], &GitOpts::default());
        if let Some(failed) = [&log, &bodies].into_iter().find(|out| out.code != 0) {
            static BAD: LazyLock<Regex> = LazyLock::new(|| Regex::new("bad revision|unknown revision").expect("bad revision"));
            return Err(if BAD.is_match(&failed.stderr) {
                Fault::with_class(format!("This repository has no commit named {shown}."), "no such commit for a code review eval", "no_history")
            } else {
                git_fault(&format!("read the history of {shown}"), &failed.stderr)
            });
        }
        let bodies: HashMap<String, String> = fields(&bodies.stdout, 2).into_iter().map(|r| (r[0].clone(), r[1].clone())).collect();
        let rows = fields(&log.stdout, 7);
        let bad_shape = rows.iter().any(|r| !SHA.is_match(&r[0]) || !SHA.is_match(&r[2]) || !r[1].is_empty() && !r[1].split(' ').all(|p| SHA.is_match(p)));
        if bad_shape {
            return Err(fault(
                format!("git's log of {shown} isn't in the form that the eval reads. A setting in this repository's git config may change how git prints it."),
                "git log in an unexpected shape for a code review eval",
            ));
        }
        static PR_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(Pull request #|Merged PR )[0-9]+: ").expect("pr prefix"));
        let mut main_line: Vec<Commit> = rows
            .into_iter()
            .map(|r| {
                let subject = r[5].clone();
                let title = if MERGE_SUBJECT.is_match(&subject) {
                    first_line(bodies.get(&r[0]).map_or("", |b| b.trim())).to_string()
                } else {
                    PR_PREFIX.replace(&subject, "").into_owned()
                };
                Commit {
                    id: r[0].clone(),
                    parents: if r[1].is_empty() { Vec::new() } else { r[1].split(' ').map(str::to_string).collect() },
                    tree: r[2].clone(),
                    seconds: r[3].parse().unwrap_or(0),
                    committer: r[4].clone(),
                    subject,
                    title,
                }
            })
            .collect();
        main_line.reverse();
        let mut position = HashMap::new();
        let mut by_short_id: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_pull_request: HashMap<u64, Vec<usize>> = HashMap::new();
        for (index, commit) in main_line.iter().enumerate() {
            position.insert(commit.id.clone(), index);
            by_short_id.entry(commit.id[..7].to_string()).or_default().push(index);
            if let Some(pr) = pr_number(&commit.subject) {
                by_pull_request.entry(pr).or_default().push(index);
            }
        }
        let partial = if shallow.stdout.trim() == "true" {
            Some("This is a shallow clone, so git holds only the newest part of the history. Run git fetch --unshallow to get the rest.".to_string())
        } else if main_line.first().is_some_and(|c| !c.parents.is_empty()) {
            Some(format!("Only the newest {} commits of {shown} were read.", group_thousands(main_line.len())))
        } else {
            None
        };
        let ignore = repo.join(".git-blame-ignore-revs");
        let blame_ignore_list = std::fs::read_dir(repo)
            .ok()
            .and_then(|entries| entries.flatten().find(|e| e.file_name() == ".git-blame-ignore-revs"))
            .filter(|e| {
                e.file_type().is_ok_and(|t| t.is_file())
                    || e.file_type().is_ok_and(|t| !t.is_dir() && !t.is_symlink()) && std::fs::metadata(&ignore).is_ok_and(|m| m.is_file())
            })
            .map(|_| ignore);
        Ok(History {
            repo: repo.to_path_buf(),
            branch: shown.to_string(),
            main_line,
            position,
            by_short_id,
            by_pull_request,
            partial,
            blame_ignore_list,
            landings: OnceCell::new(),
        })
    }

    fn pulls(&self, pr: u64) -> &[usize] {
        self.by_pull_request.get(&pr).map_or(&[], Vec::as_slice)
    }

    fn git_must(&self, what: &str, args: Vec<String>, input: Option<&[u8]>) -> Result<String, Fault> {
        let out = git(&self.repo, &args, &GitOpts { input, ..GitOpts::default() });
        if out.code != 0 {
            return Err(git_fault(what, &out.stderr));
        }
        Ok(out.stdout)
    }

    fn landings(&self) -> Result<&HashMap<String, usize>, Fault> {
        if let Some(found) = self.landings.get() {
            return Ok(found);
        }
        let last = self.main_line.last().map_or(String::new(), |c| c.id.clone());
        let first = self.main_line.first().map_or(String::new(), |c| c.id.clone());
        let listed = self.git_must(&format!("list the commits of {}", self.branch), strs(&["rev-list", "--parents", &last, &format!("^{first}")]), None)?;
        let parents: HashMap<&str, Vec<&str>> = listed
            .split('\n')
            .map(|line| {
                let mut parts = line.split(' ');
                (parts.next().unwrap_or(""), parts.collect())
            })
            .collect();
        let mut out: HashMap<String, usize> = HashMap::new();
        for (index, commit) in self.main_line.iter().enumerate() {
            let mut stack: Vec<String> = commit.parents.iter().skip(1).cloned().collect();
            while let Some(next) = stack.pop() {
                if let Some(theirs) = parents.get(next.as_str()) {
                    if !self.position.contains_key(&next) && !out.contains_key(&next) {
                        out.insert(next.clone(), index);
                        stack.extend(theirs.iter().map(|p| p.to_string()));
                    }
                }
            }
        }
        let _ = self.landings.set(out);
        Ok(self.landings.get().expect("set"))
    }

    fn landed(&self, id: &str) -> Result<Option<usize>, Fault> {
        if let Some(at) = self.position.get(id) {
            return Ok(Some(*at));
        }
        Ok(self.landings()?.get(id).copied())
    }

    fn commit_named(&self, name: &str) -> Option<String> {
        if self.position.contains_key(name) {
            return Some(name.to_string());
        }
        let out = git_args(&self.repo, &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{name}^{{commit}}")], &GitOpts::default());
        let id = out.stdout.trim();
        (out.code == 0 && !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())).then(|| id.to_string())
    }

    fn run_of(&self, commits: &[usize]) -> Option<String> {
        let start = commits.first().copied().unwrap_or(0);
        commits
            .iter()
            .enumerate()
            .all(|(i, at)| *at == start + i)
            .then(|| format!("{}..{}", self.main_line[commits[0]].id, self.main_line[*commits.last().expect("some")].id))
    }

    fn same_push(&self, other: Option<&Commit>, commit: &Commit) -> bool {
        other.is_some_and(|e| {
            e.parents.len() == 1 && e.committer == commit.committer && (e.seconds - commit.seconds).abs() <= SAME_PUSH_SECONDS && pr_number(&e.subject).is_none()
        })
    }

    fn change_at(&self, index: usize) -> Resolved {
        let commit = self.main_line.get(index);
        let Some((commit, base)) = commit.and_then(|c| c.parents.first().map(|p| (c, p.clone()))) else {
            let shown = commit.map_or("undefined".to_string(), |c| c.id.clone());
            return Err(format!(
                "{shown} has no parent here: it is the repository's first commit, or where a shallow clone's history starts. So there is no commit to review it against."
            ));
        };
        if index > 0 && self.main_line[index - 1].tree == commit.tree {
            return Err(format!("{} changes no file, so there is nothing to review.", commit.id));
        }
        let pr = pr_number(&commit.subject);
        let mut notes: Vec<String> = Vec::new();
        let mut carries: Vec<u64> = Vec::new();
        if commit.parents.len() > 1 {
            let range = format!("{base}..{}", commit.id);
            let out = git_args(&self.repo, &["log", "--format=%s", &format!("--max-count={MERGE_LOG_LIMIT}"), "--end-of-options", &range], &GitOpts::default());
            carries = dedupe(out.stdout.split('\n').filter_map(pr_number).filter(|n| Some(*n) != pr));
            carries.sort_unstable();
            if pr.is_none() && count(&out.stdout, "\n") != 2 {
                notes.push("This merge's subject names no pull request: it may be one pull request, someone's pull of the branch itself, or a whole release.".into());
            }
            if commit.parents.len() > 2 {
                notes.push(format!("This merge joins {} branches at once.", commit.parents.len() - 1));
            }
            if !carries.is_empty() {
                notes.push(format!(
                    "This merge brought in commits that name other pull requests ({}), so its diff may hold more than one pull request's change.",
                    carries.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ")
                ));
            }
            if out.code != 0 {
                notes.push("git could not list the commits that this merge brought in.".into());
            }
        } else if pr.is_none() {
            let (mut first, mut last) = (index, index);
            while first > 0 && self.same_push(self.main_line.get(first - 1), commit) {
                first -= 1;
            }
            while self.same_push(self.main_line.get(last + 1), commit) {
                last += 1;
            }
            notes.push("This commit's subject names no pull request. From git alone it may be a whole pull request, a direct push, or one commit of a pull request that was merged by rebase.".into());
            notes.push(if first < last {
                format!(
                    "{} commits in a row were committed within seconds of each other. If they are one pull request, resolve {}..{} instead.",
                    last - first + 1,
                    self.main_line[first].id,
                    self.main_line[last].id
                )
            } else {
                "If it is one of several, resolve FIRST..LAST instead.".into()
            });
        }
        if let Some(pr) = pr {
            let named = self.pulls(pr);
            if named.len() > 1 {
                notes.push(format!(
                    "{} commits on {} name pull request {pr}, and this is one of them.{}",
                    named.len(),
                    self.branch,
                    self.run_of(named).map_or(String::new(), |r| format!(" If they are one pull request merged by rebase, resolve {r} instead."))
                ));
            }
        }
        Ok(Change {
            base,
            head: commit.id.clone(),
            style: if commit.parents.len() > 1 {
                "merge"
            } else if pr.is_some() {
                "squash"
            } else {
                "commit"
            },
            pr,
            carries,
            subject: commit.subject.clone(),
            commits: vec![commit.id.clone()],
            landed_at: landed_at(commit),
            note: (!notes.is_empty()).then(|| notes.join(" ")),
        })
    }

    fn resolve(&self, reference: &str) -> Result<Resolved, Fault> {
        static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:#([0-9]+)|([0-9]{1,6}))$").expect("pr ref"));
        let shallow = self.partial.as_ref().map_or(String::new(), |p| format!(" {p}"));
        if let Some(found) = NUMBER.captures(reference) {
            let digits: String = [found.get(1), found.get(2)].iter().flatten().map(|m| m.as_str()).collect();
            let pr = digits.parse::<f64>().unwrap_or(0.0);
            let shown = super::format::js_number(pr);
            let named = self.by_pull_request.get(&(pr as u64)).map_or(&[][..], Vec::as_slice);
            if named.len() == 1 {
                return Ok(self.change_at(named[0]));
            }
            return Ok(Err(if named.is_empty() {
                format!(
                    "No commit on {} names pull request {shown}. It may have been merged by rebase (give FIRST..LAST), or into another branch that later merged here (give one of its commits).{shallow}",
                    self.branch
                )
            } else {
                format!(
                    "{} commits on {} name pull request {shown}: {}. {} the one you mean.",
                    named.len(),
                    self.branch,
                    named.iter().map(|i| self.main_line[*i].id.clone()).collect::<Vec<_>>().join(", "),
                    match self.run_of(named) {
                        None => "Give".to_string(),
                        Some(r) => format!("If they are one pull request merged by rebase, give {r}. Otherwise give"),
                    }
                )
            }));
        }
        let parts: Vec<&str> = reference.split("..").collect();
        let first = parts[0];
        let last = parts.get(1).copied().unwrap_or(first);
        let extra = parts.len() > 2;
        let from = self.commit_named(first);
        let to = if last == first { from.clone() } else { self.commit_named(last) };
        let (Some(from), Some(to)) = (from.clone(), to.clone()) else {
            let shown = if extra || first.is_empty() || last.is_empty() {
                reference
            } else if from.is_none() {
                first
            } else {
                last
            };
            return Ok(Err(format!("git knows no commit called {shown}. Give a pull request number (#12), a commit, or FIRST..LAST.")));
        };
        if extra {
            return Ok(Err(format!("git knows no commit called {reference}. Give a pull request number (#12), a commit, or FIRST..LAST.")));
        }
        let Some(at) = self.landed(&to)? else {
            return Ok(Err(format!("{to} is not part of {}.{shallow}", self.branch)));
        };
        if from == to {
            let change = self.change_at(at);
            return Ok(match change {
                Ok(c) if c.head != to => {
                    let lead = c.note.as_ref().map_or(String::new(), |n| format!("{n} "));
                    let note = format!(
                        "{lead}{to} is not on {} itself: it came in with this merge, whose diff may hold more than the pull request that you have in mind.",
                        self.branch
                    );
                    Ok(Change { note: Some(note), ..c })
                }
                other => other,
            });
        }
        if self.main_line[at].id != to {
            return Ok(Err(format!("{to} came into {} through the merge {}. Give that commit instead.", self.branch, self.main_line[at].id)));
        }
        let start = self.position.get(&from).copied().unwrap_or(at + 1);
        let span: &[Commit] = if start <= at { &self.main_line[start..=at] } else { &[] };
        let (Some(oldest), Some(newest)) = (span.first(), span.last()) else {
            return Ok(Err(format!("{reference} is not a run of commits on {}, oldest first.", self.branch)));
        };
        let Some(base) = oldest.parents.first().cloned() else {
            return Ok(self.change_at(at + 1 - span.len()));
        };
        if let Some(merge) = span.iter().find(|c| c.parents.len() > 1) {
            return Ok(Err(format!("{} is a merge, so {reference} is not one pull request merged by rebase. Give each pull request on its own.", merge.id)));
        }
        if at >= span.len() && self.main_line[at - span.len()].tree == newest.tree {
            return Ok(Err(format!("{reference} changes no file in the end, so there is nothing to review.")));
        }
        let named: Vec<Option<u64>> = dedupe(span.iter().map(|c| pr_number(&c.subject)));
        let numbers: Vec<u64> = named.iter().flatten().copied().collect();
        let only = if named.len() == 1 { numbers.first().copied() } else { None };
        Ok(Ok(Change {
            base,
            head: to,
            style: "rebase",
            pr: only,
            carries: if only.is_none() { numbers.clone() } else { Vec::new() },
            subject: newest.subject.clone(),
            commits: span.iter().map(|c| c.id.clone()).collect(),
            landed_at: landed_at(newest),
            note: if only.is_some() || numbers.is_empty() {
                None
            } else {
                Some(format!(
                    "The commits of this range name {}{}. If those are pull requests, the range is more than one: resolve each on its own. If they are issues, it may well be one pull request merged by rebase.",
                    numbers.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", "),
                    if named.len() > numbers.len() { ", and some name none" } else { "" }
                ))
            },
        }))
    }

    fn covered(&self, cases: &[(String, String)]) -> Result<HashSet<String>, Fault> {
        let mut out = HashSet::new();
        for (base, head) in cases {
            let Some(at) = self.landed(head)? else { continue };
            let from = match self.position.get(base) {
                Some(b) if self.position.contains_key(head) && *b < at => b + 1,
                _ => at,
            };
            for commit in &self.main_line[from..=at] {
                out.insert(commit.id.clone());
            }
        }
        Ok(out)
    }

    fn revert_depth(&self, index: usize) -> usize {
        static REVERTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^(?:Revert ")+"#).expect("reverts"));
        let title = self.main_line.get(index).map_or("", |c| c.title.as_str());
        REVERTS.find(title).map_or(0, |m| m.as_str().matches("Revert").count())
    }

    fn named_in(&self, message: &str, last: isize) -> (Vec<usize>, Vec<String>) {
        static CHANGES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^changes made to \w+").expect("changes made"));
        static NAMED: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
            fancy_regex::Regex::new(r"(?:^|[^0-9A-Za-z_/])#([0-9]+)(?![0-9A-Za-z_])|(?<![0-9A-Za-z_])([0-9a-f]{7,64})(?![0-9A-Za-z_])").expect("named")
        });
        let text = CHANGES.replace_all(message, "").into_owned();
        let mut names = Vec::new();
        let mut elsewhere = Vec::new();
        for found in NAMED.captures_iter(&text).flatten().take(NAMES) {
            let pr = found.get(1).map(|m| m.as_str().to_string());
            let sha = found.get(2).map_or(String::new(), |m| m.as_str().to_string());
            let matches: Vec<usize> = match &pr {
                Some(pr) => self.pulls(pr.parse::<f64>().unwrap_or(-1.0) as u64).to_vec(),
                None => self.by_short_id.get(&sha[..7]).map_or(Vec::new(), |list| list.iter().copied().filter(|i| self.main_line[*i].id.starts_with(&sha)).collect()),
            };
            if matches.len() == 1 && matches[0] as isize <= last {
                names.push(matches[0]);
            } else if matches.is_empty() && pr.is_none() {
                elsewhere.push(sha);
            }
        }
        (names, elsewhere)
    }

    fn reverted(&self, message: &str, title: &str) -> Result<Vec<usize>, Fault> {
        static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^Revert ".*?\(#([0-9]+)\)""#).expect("revert title"));
        static BODY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^Reverts \S*#([0-9]+)|^This reverts commit ([0-9a-f]{7,64})").expect("revert body"));
        let mut refs: Vec<String> = TITLE.captures_iter(title).map(|c| format!("#{}", &c[1])).collect();
        refs.extend(BODY.captures_iter(message).map(|c| match c.get(2) {
            Some(sha) => sha.as_str().to_string(),
            None => format!("#{}", &c[1]),
        }));
        let mut out = Vec::new();
        for reference in refs {
            if let Ok(change) = self.resolve(&reference)? {
                if let Some(at) = self.position.get(&change.head) {
                    out.push(*at);
                }
            }
        }
        Ok(out)
    }

    fn touched(&self, from: &str, to: &str, extra: &[String]) -> Result<(Vec<(String, Vec<(usize, bool)>)>, bool), Fault> {
        let mut args = strs(&QUOTE_OFF);
        args.push("diff".into());
        args.extend(strs(&DIFF_OPTS));
        args.extend(strs(&["--find-renames", from, to]));
        args.extend(extra.iter().cloned());
        let diff = self.git_must(&format!("compare {from} with {to}"), args, None)?;
        let (hunks, skipped) = hunks(&diff);
        let mut files: Vec<(String, Vec<(usize, bool)>)> = Vec::new();
        for hunk in hunks.iter().filter(|h| h.start > 0) {
            let at = match files.iter().position(|(p, _)| *p == hunk.path) {
                Some(at) => at,
                None => {
                    files.push((hunk.path.clone(), Vec::new()));
                    files.len() - 1
                }
            };
            let lines = &mut files[at].1;
            let mut set = |line: usize, value: bool| match lines.iter_mut().find(|(l, _)| *l == line) {
                Some(slot) => slot.1 = value,
                None => lines.push((line, value)),
            };
            if hunk.removed == 0 {
                set(hunk.start, false);
            }
            for line in hunk.start..hunk.start + hunk.removed {
                set(line, true);
            }
        }
        Ok((files, skipped))
    }

    fn writers(&self, change: &Change, floor: Option<&str>) -> Result<(Vec<(String, &'static str)>, bool), Fault> {
        let (files, skipped) = self.touched(&change.base, &change.head, &[])?;
        struct Blamed {
            file: String,
            lines: Vec<(usize, bool)>,
            blame: super::git::GitOut,
        }
        let blamed: Vec<Blamed> = files
            .iter()
            .take(BLAME_FILES)
            .map(|(file, lines)| {
                let mut head = strs(&["blame", "--porcelain", "--no-textconv", "-w"]);
                head.extend(lines.iter().take(BLAME_LINES).map(|(l, _)| format!("-L{l},{l}")));
                let mut tail: Vec<String> = floor.map(|f| vec![format!("^{f}")]).unwrap_or_default();
                tail.extend([change.base.clone(), "--".into(), file.clone()]);
                let mut first = head.clone();
                if let Some(list) = &self.blame_ignore_list {
                    first.push(format!("--ignore-revs-file={}", list.display()));
                }
                first.extend(tail.iter().cloned());
                let mut blame = git(&self.repo, &first, &GitOpts::default());
                if blame.code != 0 {
                    let mut second = head;
                    second.push("--no-ignore-revs-file".into());
                    second.extend(tail);
                    blame = git(&self.repo, &second, &GitOpts::default());
                }
                Blamed { file: file.clone(), lines: lines.clone(), blame }
            })
            .collect();
        if let Some(first) = blamed.first() {
            if blamed.iter().all(|b| b.blame.code != 0) {
                return Err(git_fault(&format!("tell who wrote {} as of {}", first.file, change.base), &first.blame.stderr));
            }
        }
        static HEADER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([0-9a-f]{40,64}) [0-9]+ ([0-9]+)").expect("blame header"));
        static WORDY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]").expect("wordy"));
        let mut out = Vec::new();
        for b in &blamed {
            let mut header: Option<(String, usize)> = None;
            let text = if b.blame.code == 0 { b.blame.stdout.as_str() } else { "" };
            for line in text.split('\n') {
                if header.is_none() {
                    header = HEADER.captures(line).map(|c| (c[1].to_string(), c[2].parse().unwrap_or(0)));
                }
                let Some((commit, number)) = header.clone() else { continue };
                if !line.starts_with('\t') {
                    continue;
                }
                if WORDY.is_match(line) {
                    let evidence = if NOT_PRODUCT.is_match(&b.file) {
                        "not_product_code"
                    } else if b.lines.iter().find(|(l, _)| *l == number).is_some_and(|(_, changed)| *changed) {
                        "changed_lines"
                    } else {
                        "next_to_lines"
                    };
                    out.push((commit, evidence));
                }
                header = None;
            }
        }
        let truncated = skipped || files.len() > BLAME_FILES || blamed.iter().any(|b| b.lines.len() > BLAME_LINES || b.blame.code != 0);
        Ok((out, truncated))
    }

    fn suspects(&self, fix_base: &str, fix_head: &str, in_set: &HashSet<String>, depth: Option<usize>, keep: usize) -> Result<(Vec<Suspect>, bool), Fault> {
        let head_at = self.position.get(fix_head).map_or(-1, |i| *i as isize);
        let base_at = self.position.get(fix_base).map_or(-1, |i| *i as isize);
        let depth_of_fix = if head_at >= 0 { self.revert_depth(head_at as usize) } else { 0 };
        if depth_of_fix > 0 && depth_of_fix % 2 == 0 {
            return Ok((Vec::new(), false));
        }
        let message = self.git_must(&format!("read the message of {fix_head}"), strs(&["log", "--format=%B", &format!("{fix_base}..{fix_head}")]), None)?;
        let mut evidence: Vec<(usize, Vec<&'static str>)> = Vec::new();
        let put = |at: usize, items: Vec<&'static str>, evidence: &mut Vec<(usize, Vec<&'static str>)>| match evidence.iter_mut().find(|(i, _)| *i == at) {
            Some(slot) => slot.1 = items,
            None => evidence.push((at, items)),
        };
        let title = if head_at >= 0 { self.main_line[head_at as usize].title.clone() } else { String::new() };
        for at in self.reverted(&message, &title)? {
            if at as isize <= base_at {
                put(at, vec!["reverted"], &mut evidence);
            }
        }
        let mut truncated = false;
        if evidence.is_empty() {
            let (mut names, elsewhere) = self.named_in(&message, base_at);
            for short in elsewhere {
                let out = git_args(&self.repo, &["rev-parse", &format!("--disambiguate={short}")], &GitOpts::default());
                let lines: Vec<&str> = out.stdout.trim().split('\n').collect();
                let only = lines[0];
                if only.is_empty() || lines.len() > 1 || !SHA.is_match(only) {
                    continue;
                }
                if let Some(at) = self.landed(only)? {
                    if at as isize <= base_at {
                        names.push(at);
                    }
                }
            }
            for at in names {
                put(at, vec!["named"], &mut evidence);
            }
            let floor_at = depth.map_or(f64::NEG_INFINITY, |d| base_at as f64 - d as f64);
            let floor = if floor_at.is_finite() && floor_at >= 0.0 { self.main_line.get(floor_at as usize).map(|c| c.id.clone()) } else { None };
            let change = Change {
                base: fix_base.to_string(),
                head: fix_head.to_string(),
                style: "commit",
                pr: None,
                carries: Vec::new(),
                subject: String::new(),
                commits: Vec::new(),
                landed_at: String::new(),
                note: None,
            };
            let (writers, cut) = self.writers(&change, floor.as_deref())?;
            truncated = cut;
            for (commit, kind) in writers {
                match self.landed(&commit)? {
                    Some(at) if !(at as f64 <= floor_at || at == 0 && self.partial.is_some()) => match evidence.iter_mut().find(|(i, _)| *i == at) {
                        Some(slot) => slot.1.push(kind),
                        None => evidence.push((at, vec![kind])),
                    },
                    _ => truncated = true,
                }
            }
        }
        let mut out = Vec::new();
        for (at, kinds) in evidence {
            let change = self.change_at(at);
            if self.revert_depth(at) % 2 == 1 {
                truncated = true;
            } else if let Ok(change) = change {
                let strong = kinds.iter().find(|k| **k == "reverted" || **k == "named").copied();
                let line_kind = if strong.is_some() || kinds.contains(&"changed_lines") {
                    "changed_lines"
                } else if kinds.contains(&"next_to_lines") {
                    "next_to_lines"
                } else {
                    "not_product_code"
                };
                out.push(Suspect {
                    in_set: change.commits.iter().any(|c| in_set.contains(c)),
                    change,
                    evidence: strong.unwrap_or(line_kind),
                    lines: kinds.iter().filter(|k| **k == line_kind).count(),
                });
            }
        }
        out.sort_by(|a, b| strength(a).cmp(&strength(b)).then(b.lines.cmp(&a.lines)));
        let more = out.len() > keep;
        out.truncate(keep);
        Ok((out, truncated || more))
    }

    fn touching(&self, commits: Vec<usize>, paths: &[String]) -> Result<Vec<usize>, Fault> {
        if paths.is_empty() || commits.is_empty() {
            return Ok(commits);
        }
        let mut args = strs(&["diff-tree", "--stdin", "--root", "-r", "--no-patch", "--"]);
        args.extend(paths.iter().map(|p| literal(p)));
        let input: String = commits
            .iter()
            .map(|i| {
                let c = &self.main_line[*i];
                format!("{}\n", std::iter::once(c.id.as_str()).chain(c.parents.iter().take(1).map(String::as_str)).collect::<Vec<_>>().join(" "))
            })
            .collect();
        let listed = self.git_must(&format!("list the commits in {}", paths.join(", ")), args, Some(input.as_bytes()))?;
        let ids: HashSet<&str> = listed.split('\n').collect();
        Ok(commits.into_iter().filter(|i| ids.contains(self.main_line[*i].id.as_str())).collect())
    }

    fn fix_log(&self, extra: Vec<String>, input: Option<&str>) -> Result<Vec<Vec<String>>, Fault> {
        let mut args = strs(&QUOTE_OFF);
        args.extend(strs(&["log", "--first-parent", "--name-only", "--no-renames", "--format=%x00%H%x00%B%x00"]));
        args.extend(extra);
        let out = self.git_must(&format!("list the reverts and fixes of {}", self.branch), args, input.map(str::as_bytes))?;
        Ok(fields(&out, 3))
    }

    fn fixes(&self, since_ms: f64, paths: &[String]) -> Result<(Vec<FixEntry>, bool), Fault> {
        let titled: Vec<usize> =
            (0..self.main_line.len()).filter(|i| self.main_line[*i].seconds as f64 * 1000.0 >= since_ms && fix_like(&self.main_line[*i].title)).collect();
        let mut keyed: Vec<String> = self
            .touching(titled, paths)?
            .into_iter()
            .map(|i| format!("{}{}", if self.main_line[i].title.starts_with("Revert \"") { 0 } else { 1 }, self.main_line[i].id))
            .collect();
        keyed.sort();
        let wanted: Vec<String> = keyed.into_iter().take(FIX_LIMIT).map(|k| format!("{}\n", &k[1..])).collect();
        let last = self.main_line.last().map_or(String::new(), |c| c.id.clone());
        let by_words = self.fix_log(
            vec!["--regexp-ignore-case".into(), "--extended-regexp".into(), format!("--grep={FIX_WORDS}"), format!("--max-count={FIX_LIMIT}"), last],
            None,
        )?;
        let by_title = if wanted.is_empty() { Vec::new() } else { self.fix_log(strs(&["--no-walk", "--stdin"]), Some(&wanted.concat()))? };
        let more = by_words.len() == FIX_LIMIT;
        let mut seen = HashSet::new();
        let rows: Vec<Vec<String>> = by_words.into_iter().chain(by_title).filter(|r| seen.insert(r[0].clone())).collect();
        let on_line: Vec<usize> = rows.iter().filter_map(|r| self.position.get(&r[0]).copied()).collect();
        let kept: HashSet<usize> = self.touching(on_line, paths)?.into_iter().collect();
        let mut out = Vec::new();
        for row in rows {
            let Some(&at) = self.position.get(&row[0]) else { continue };
            let commit = &self.main_line[at];
            let Some(base) = commit.parents.first() else { continue };
            if !kept.contains(&at) || !fix_like(&row[1]) {
                continue;
            }
            let names = !self.named_in(&row[1], at as isize - 1).0.is_empty();
            let titled = fix_like(&commit.title);
            let product = row[2].split('\n').any(|l| !l.is_empty() && !NOT_PRODUCT.is_match(l));
            let recent = commit.seconds as f64 * 1000.0 >= since_ms;
            out.push(FixEntry {
                at,
                base: base.clone(),
                head: row[0].clone(),
                group: [product && recent, product, true].iter().position(|b| *b).unwrap_or(2),
                rank: [self.revert_depth(at) > 0, titled && names, titled, names, true].iter().position(|b| *b).unwrap_or(4),
            });
        }
        Ok((out, more))
    }

    fn changed_by(&self, head: &str, until: &str, lines: &[(String, usize)]) -> Result<Vec<Value>, Fault> {
        if lines.is_empty() {
            return Ok(Vec::new());
        }
        let mut args = strs(&QUOTE_OFF);
        args.extend(strs(&["log", "--first-parent", "--reverse", "--patch"]));
        args.extend(strs(&DIFF_OPTS));
        args.extend(strs(&["--no-renames", "-w", "--format=%x00%H", &format!("{head}..{until}"), "--"]));
        args.extend(dedupe(lines.iter().map(|(f, _)| literal(f))));
        let log = self.git_must(&format!("read what changed after {head}"), args, None)?;
        static SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|\n)\x00").expect("split"));
        let mut tracked: Vec<(String, usize)> = lines.to_vec();
        let mut found: Vec<(String, String, usize)> = Vec::new();
        for part in SPLIT.split(&log).skip(1) {
            let commit = first_line(part).to_string();
            let (patch, _) = hunks(part);
            let mut changed = 0;
            tracked = tracked
                .into_iter()
                .filter_map(|(file, line)| {
                    let before: Vec<&Hunk> = patch.iter().filter(|h| h.path == file && h.start <= line).collect();
                    let last = before.last();
                    let inside = last.is_some_and(|h| line < h.start + h.removed);
                    let at_insert = last.is_some_and(|h| h.removed == 0 && h.start == line);
                    changed += usize::from(inside || at_insert);
                    let upto = if at_insert { before.len() - 1 } else { before.len() };
                    let shift: isize = before[..upto].iter().map(|h| h.added as isize - h.removed as isize).sum();
                    (!inside).then(|| (file, (line as isize + shift) as usize))
                })
                .collect();
            let title = self.position.get(&commit).map_or(String::new(), |i| self.main_line[*i].title.clone());
            found.push((commit, title, changed));
        }
        found.retain(|f| f.2 > 0);
        found.sort_by(|a, b| fix_like(&b.1).cmp(&fix_like(&a.1)).then(b.2.cmp(&a.2)));
        Ok(found.into_iter().take(CHANGED_BY).map(|(commit, title, lines)| json!({"commit": commit, "title": title, "lines": lines})).collect())
    }

    fn age_days(&self, seconds: i64) -> i64 {
        let newest = self.main_line.last().map_or(0, |c| c.seconds);
        ((newest - seconds) as f64 * 1000.0 / DAY_MS).floor() as i64
    }
}

fn group_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[derive(Clone, Debug)]
struct Hunk {
    path: String,
    start: usize,
    removed: usize,
    added: usize,
}

fn hunks(diff: &str) -> (Vec<Hunk>, bool) {
    static OLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^--- a/(.*?)\t?$").expect("old path"));
    static AT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^@@ -([0-9]+)(?:,([0-9]+))? \+[0-9]+(?:,([0-9]+))? @@").expect("hunk"));
    let mut out = Vec::new();
    let mut skipped = false;
    let mut path: Option<String> = None;
    let mut left = 0usize;
    for line in diff.split('\n') {
        if left > 0 {
            if !line.starts_with('\\') {
                left -= 1;
            }
            continue;
        }
        if line.starts_with("--- ") {
            path = OLD.captures(line).map(|c| c[1].to_string());
            skipped |= line.starts_with("--- \"");
            continue;
        }
        let Some(found) = AT.captures(line) else { continue };
        let removed = found.get(2).map_or(1, |m| m.as_str().parse().unwrap_or(0));
        let added = found.get(3).map_or(1, |m| m.as_str().parse().unwrap_or(0));
        left = removed + added;
        if let Some(path) = &path {
            out.push(Hunk { path: path.clone(), start: found[1].parse().unwrap_or(0), removed, added });
        }
    }
    (out, skipped)
}

#[derive(Clone, Debug)]
struct Suspect {
    change: Change,
    evidence: &'static str,
    lines: usize,
    in_set: bool,
}

impl Suspect {
    fn value(&self) -> Value {
        json!({"change": self.change.value(), "evidence": self.evidence, "lines": self.lines, "in_set": self.in_set})
    }
}

fn strength(s: &Suspect) -> usize {
    let key = if s.evidence == "named" && s.lines > 0 { "named with lines" } else { s.evidence };
    EVIDENCE.iter().position(|e| *e == key).unwrap_or(EVIDENCE.len())
}

#[derive(Clone, Debug)]
struct FixEntry {
    at: usize,
    base: String,
    head: String,
    group: usize,
    rank: usize,
}

type Errors = Vec<String>;

fn failures_note(errors: &Errors) -> Vec<String> {
    match errors.first() {
        None => Vec::new(),
        Some(first) => vec![format!(
            "git failed on {} {}, so this list may be short. The first error: {first}",
            errors.len(),
            words(errors.len(), "change")
        )],
    }
}

fn names_fix(head: &str, pr: Option<u64>) -> Regex {
    let pattern = match pr {
        None => regex::escape(&head[..7.min(head.len())]),
        Some(n) => format!(r"{}|\b{n}\b", &head[..7.min(head.len())]),
    };
    Regex::new(&pattern).expect("source pattern")
}

struct FindOptions<'a> {
    cases: &'a [Case],
    limit: usize,
    paths: &'a [String],
}

fn candidates(h: &History, o: &FindOptions<'_>, now_ms: f64) -> Result<(Vec<Value>, Vec<String>), Fault> {
    let newest_ms = h.main_line.last().map_or(0.0, |c| c.seconds as f64 * 1000.0);
    let since = now_ms.min(newest_ms) - RECENT_DAYS * DAY_MS;
    let per_case: Vec<HashSet<String>> = o.cases.iter().map(|c| h.covered(&[(c.base.clone(), c.head.clone())])).collect::<Result<_, _>>()?;
    let (fixes, more) = h.fixes(since, o.paths)?;
    let all: HashSet<String> = per_case.iter().flatten().cloned().collect();
    let sources: String = o.cases.iter().map(|c| c.source.clone().unwrap_or_default()).collect::<Vec<_>>().join("\n");
    let known: HashSet<String> = fixes
        .iter()
        .filter(|f| names_fix(&f.head, pr_number(h.main_line.get(f.at).map_or("", |c| &c.subject))).is_match(&sources))
        .map(|f| f.head.clone())
        .collect();
    let mut ordered = fixes.clone();
    ordered.sort_by(|a, b| {
        known
            .contains(&a.head)
            .cmp(&known.contains(&b.head))
            .then(a.group.cmp(&b.group))
            .then(a.rank.cmp(&b.rank))
            .then(if a.group == 0 { crate::agent_import::locale_compare(&a.head, &b.head) } else { std::cmp::Ordering::Equal })
    });
    ordered.truncate(TRACES);
    let mut found: Vec<(usize, Change, Vec<Suspect>, bool)> = Vec::new();
    let mut errors: Errors = Vec::new();
    let mut queue: std::collections::VecDeque<FixEntry> = ordered.into();
    while !queue.is_empty() && found.len() < o.limit {
        let take = o.limit - found.len();
        let batch: Vec<FixEntry> = (0..take).filter_map(|_| queue.pop_front()).collect();
        for fix in batch {
            let attempt = (|| -> Result<Option<(usize, Change, Vec<Suspect>, bool)>, Fault> {
                let (suspects, truncated) = h.suspects(&fix.base, &fix.head, &all, Some(5000), 3)?;
                let change = h.change_at(fix.at);
                let Ok(change) = change else { return Ok(None) };
                if suspects.is_empty() {
                    return Ok(None);
                }
                let pattern = names_fix(&change.head, change.pr);
                let covered = o.cases.iter().enumerate().any(|(q, case)| {
                    suspects.iter().any(|s| s.change.commits.iter().any(|c| per_case[q].contains(c))) && (case.is_test() || pattern.is_match(case.source.as_deref().unwrap_or("")))
                });
                Ok((!covered).then_some((fix.group, change, suspects, truncated)))
            })();
            match attempt {
                Ok(Some(entry)) => found.push(entry),
                Ok(None) => {}
                Err(error) if error.is_refusal() => errors.push(error.message),
                Err(error) => return Err(error),
            }
        }
    }
    found.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(match (a.2.first(), b.2.first()) {
                (Some(x), Some(y)) => strength(x).cmp(&strength(y)),
                _ => std::cmp::Ordering::Equal,
            })
            .then_with(|| b.1.landed_at.cmp(&a.1.landed_at))
    });
    let mut warnings = failures_note(&errors);
    if found.len() < o.limit && (more || fixes.len() > TRACES) {
        warnings.push(format!(
            "The search stopped with fixes left to look at (it traces {TRACES} at most). Find more with git log, and pass them to --trace."
        ));
    }
    let values =
        found.into_iter().map(|(_, fix, suspects, truncated)| json!({"fix": fix.value(), "suspects": suspects.iter().map(Suspect::value).collect::<Vec<_>>(), "truncated": truncated})).collect();
    Ok((values, warnings))
}

fn trace(h: &History, reference: &str, cases: &[Case]) -> Result<Map<String, Value>, Fault> {
    let mut out = Map::new();
    match h.resolve(reference)? {
        Err(error) => {
            out.insert("ok".into(), false.into());
            out.insert("error".into(), error.into());
        }
        Ok(fix) => {
            let attempt = (|| -> Result<(Vec<Suspect>, bool), Fault> {
                let covered = h.covered(&cases.iter().map(|c| (c.base.clone(), c.head.clone())).collect::<Vec<_>>())?;
                h.suspects(&fix.base, &fix.head, &covered, None, 10)
            })();
            match attempt {
                Ok((suspects, truncated)) => {
                    out.insert("ok".into(), true.into());
                    out.insert(
                        "value".into(),
                        json!({"fix": fix.value(), "suspects": suspects.iter().map(Suspect::value).collect::<Vec<_>>(), "truncated": truncated}),
                    );
                }
                Err(error) if error.is_refusal() => {
                    out.insert("ok".into(), false.into());
                    out.insert("error".into(), error.message.into());
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(out)
}

fn controls(h: &History, like: &Change, o: &FindOptions<'_>) -> Result<(Vec<Value>, Vec<String>), Fault> {
    let like_ms = chrono::DateTime::parse_from_rfc3339(&like.landed_at).map_or(0.0, |d| d.timestamp_millis() as f64);
    let anchor = h.position.get(&like.head).copied().unwrap_or(0) as isize;
    let Some(newest) = h.main_line.last() else { return Ok((Vec::new(), Vec::new())) };
    let mut near: Vec<usize> = (0..h.main_line.len())
        .filter(|i| h.age_days(h.main_line[*i].seconds) as f64 >= QUIET_DAYS && !fix_like(&h.main_line[*i].title))
        .collect();
    near.sort_by_key(|i| (*i as isize - anchor).abs());
    near.truncate(CONTROL_SCAN);
    let mut pool = h.touching(near, o.paths)?;
    pool.truncate(CONTROL_POOL);
    let covered = h.covered(&o.cases.iter().map(|c| (c.base.clone(), c.head.clone())).collect::<Vec<_>>())?;
    let mut input: Vec<String> = like.commits.clone();
    input.extend(pool.iter().map(|i| h.main_line[*i].id.clone()));
    input.push(String::new());
    let mut args = strs(&QUOTE_OFF);
    args.extend(strs(&["log", "--no-walk", "--stdin", "--first-parent", "--numstat", "--no-renames", "--format=%x00%H%x00%B%x00"]));
    let sized = h.git_must(&format!("size the changes around {}", like.head), args, Some(input.join("\n").as_bytes()))?;
    struct Sized {
        at: usize,
        message: String,
        lines: f64,
        files: Vec<String>,
    }
    let rows: Vec<Sized> = fields(&sized, 3)
        .into_iter()
        .filter_map(|r| {
            let at = *h.position.get(&r[0])?;
            let stats: Vec<Vec<String>> = r[2]
                .split('\n')
                .filter(|l| !l.is_empty())
                .map(|l| l.split('\t').map(str::to_string).collect::<Vec<_>>())
                .filter(|cols| !LOCKFILE.is_match(cols.get(2).map_or("", String::as_str)))
                .collect();
            let number = |text: Option<&String>| text.and_then(|t| t.parse::<f64>().ok()).filter(|n| !n.is_nan()).unwrap_or(0.0);
            Some(Sized {
                at,
                message: r[1].clone(),
                lines: stats.iter().map(|c| number(c.first()) + number(c.get(1))).sum(),
                files: stats.iter().map(|c| c.get(2).cloned().unwrap_or_default()).filter(|f| !NOT_PRODUCT.is_match(f)).collect(),
            })
        })
        .collect();
    let size = rows.iter().filter(|r| like.commits.contains(&h.main_line[r.at].id)).map(|r| r.lines).sum::<f64>().max(1.0);
    let mut fit: Vec<&Sized> = rows
        .iter()
        .filter(|r| {
            let id = &h.main_line[r.at].id;
            r.lines > 0.0 && !r.files.is_empty() && r.files.len() <= CONTROL_FILES && !fix_like(&r.message) && !covered.contains(id) && !like.commits.contains(id)
        })
        .collect();
    fit.sort_by(|a, b| {
        let ratio = |r: &Sized| (r.lines / size).ln().abs();
        let gap = |r: &Sized| (h.main_line[r.at].seconds as f64 * 1000.0 - like_ms).abs();
        ratio(a).partial_cmp(&ratio(b)).unwrap_or(std::cmp::Ordering::Equal).then(gap(a).partial_cmp(&gap(b)).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut picked: Vec<(&Sized, Change)> = Vec::new();
    for row in fit {
        if picked.len() >= CONTROL_TRIES.max(o.limit) {
            break;
        }
        let commit = &h.main_line[row.at];
        let Ok(change) = h.change_at(row.at) else { continue };
        let doubtful = match change.style {
            "commit" => h.same_push(row.at.checked_sub(1).and_then(|i| h.main_line.get(i)), commit) || h.same_push(h.main_line.get(row.at + 1), commit),
            "merge" => commit.parents.len() > 2 || !change.carries.is_empty(),
            _ => change.note.is_some(),
        };
        if !doubtful {
            picked.push((row, change));
        }
    }
    if picked.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let grep: Vec<String> = picked
        .iter()
        .flat_map(|(_, c)| std::iter::once(c.head[..7].to_string()).chain(c.pr.map(|n| format!("#{n}"))))
        .collect();
    let oldest = picked.iter().map(|(r, _)| r.at).min().unwrap_or(0);
    let later = h.git_must(
        &format!("look for later fixes of the changes around {}", like.head),
        vec![
            "log".into(),
            "--extended-regexp".into(),
            format!("--grep={}", grep.join("|")),
            "--grep=^This reverts commit ".into(),
            "--format=%x00%H%x00%B".into(),
            newest.id.clone(),
            format!("^{}", h.main_line[oldest].id),
        ],
        None,
    )?;
    let mut fixed: HashSet<usize> = HashSet::new();
    for row in fields(&later, 2) {
        if !fix_like(&row[1]) {
            continue;
        }
        let before = h.landed(&row[0])?.map_or(-1, |i| i as isize - 1);
        fixed.extend(h.named_in(&row[1], before).0);
        fixed.extend(h.reverted(&row[1], "")?);
    }
    struct Measured {
        control: Map<String, Value>,
        share: f64,
        until: String,
        changed: Vec<(String, usize)>,
        head: String,
    }
    let mut measured: Vec<Measured> = Vec::new();
    let mut errors: Errors = Vec::new();
    for (row, change) in &picked {
        if measured.iter().filter(|m| m.share == 0.0).count() == o.limit {
            break;
        }
        if fixed.contains(&row.at) {
            continue;
        }
        let commit = &h.main_line[row.at];
        let mut scope = strs(&["-w", "--"]);
        scope.extend(row.files.iter().map(|f| literal(f)));
        let quiet_ms = QUIET_DAYS * DAY_MS;
        let last_quiet = h.main_line.iter().rposition(|c| (c.seconds - commit.seconds) as f64 * 1000.0 <= quiet_ms).map_or(-1, |i| i as isize);
        let until_at = (row.at as isize + LATER_COMMITS as isize).max(last_quiet);
        let until = h.main_line.get(until_at as usize).unwrap_or(newest);
        let attempt = (|| -> Result<Option<Measured>, Fault> {
            let (own, _) = h.touched(&change.head, &change.base, &scope)?;
            let (since, _) = h.touched(&change.head, &until.id, &scope)?;
            let lines: Vec<(String, usize)> = own.iter().flat_map(|(file, l)| l.iter().map(move |(n, _)| (file.clone(), *n))).collect();
            let changed: Vec<(String, usize)> =
                lines.iter().filter(|(file, n)| since.iter().any(|(f, l)| f == file && l.iter().any(|(m, _)| m == n))).cloned().collect();
            if lines.is_empty() || row.files.iter().any(|f| f.starts_with('"')) {
                return Ok(None);
            }
            let mut control = Map::new();
            control.insert("change".into(), change.value());
            control.insert("lines".into(), super::format::num(row.lines));
            control.insert("age_days".into(), h.age_days(commit.seconds).into());
            control.insert("lines_changed_since".into(), changed.len().into());
            Ok(Some(Measured { share: changed.len() as f64 / lines.len() as f64, control, until: until.id.clone(), changed, head: change.head.clone() }))
        })();
        match attempt {
            Ok(Some(m)) => measured.push(m),
            Ok(None) => {}
            Err(error) if error.is_refusal() => errors.push(error.message),
            Err(error) => return Err(error),
        }
    }
    measured.sort_by(|a, b| a.share.partial_cmp(&b.share).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = Vec::new();
    for m in measured {
        if out.len() == o.limit {
            break;
        }
        match h.changed_by(&m.head, &m.until, &m.changed) {
            Ok(by) => {
                let mut control = m.control;
                control.insert("changed_by".into(), Value::Array(by));
                out.push(Value::Object(control));
            }
            Err(error) if error.is_refusal() => errors.push(error.message),
            Err(error) => return Err(error),
        }
    }
    Ok((out, failures_note(&errors)))
}

fn nothing_in(paths: Option<&[String]>, found: usize) -> Vec<String> {
    match paths {
        Some(paths) if found == 0 => vec![format!(
            "Found nothing in {}. --path takes exact paths from the repository's top folder, with no wildcards. Try a wider folder.",
            paths.join(", ")
        )],
        _ => Vec::new(),
    }
}

fn answer(h: &History, warnings: Vec<String>, body: Vec<(&str, Value)>, all_ok: bool) -> Outcome {
    let mut map = Map::new();
    map.insert("branch".into(), h.branch.clone().into());
    let mut listed: Vec<String> = h.partial.iter().cloned().collect();
    listed.extend(warnings);
    map.insert("warnings".into(), listed.into());
    for (key, value) in body {
        map.insert(key.into(), value);
    }
    let text = format!("{}\n", json_pretty(&Value::Object(map)));
    if all_ok { Outcome::Done(text) } else { Outcome::Partly { code: "bad_ref", stdout: text } }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FindArgs {
    pub(crate) resolve: Option<Vec<String>>,
    pub(crate) trace: Option<Vec<String>>,
    pub(crate) controls_for: Option<String>,
    pub(crate) limit: Option<String>,
    pub(crate) path: Option<Vec<String>>,
}

fn origin_default(repo: &Path) -> Option<String> {
    let head = git_args(repo, &["symbolic-ref", "-q", "--no-recurse", "--end-of-options", "refs/remotes/origin/HEAD"], &GitOpts::default());
    let exists = |name: &str| git_args(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{name}")], &GitOpts::default()).code == 0;
    if head.code == 0 {
        if let Some(name) = head.stdout.trim().strip_prefix("refs/remotes/origin/") {
            if !name.is_empty() && exists(name) {
                return Some(name.to_string());
            }
        }
    }
    ["main", "master"].iter().find(|name| exists(name)).map(|name| name.to_string())
}

pub(crate) fn find(place: &Place, args: &FindArgs, now_ms: f64) -> Result<Outcome, Fault> {
    if [args.resolve.is_some(), args.trace.is_some(), args.controls_for.is_some()].iter().filter(|b| **b).count() > 1 {
        return Ok(refused("bad_usage", "Give only one of --resolve, --trace, and --controls-for."));
    }
    if args.limit.as_deref().is_some_and(|l| !positive_whole(l)) {
        return Ok(refused("bad_usage", "--limit must be a whole number above 0."));
    }
    if args.path.as_ref().is_some_and(|p| p.iter().any(String::is_empty)) {
        return Ok(refused("bad_usage", "--path must name a folder or a file."));
    }
    let cases = match read_set_file(place, CASES_FILE) {
        SetFile::Text(text) => match read_cases(&text, CASES_FILE) {
            Ok(cases) => cases,
            Err(errors) => return Ok(refused("bad_set", &errors.join("\n"))),
        },
        SetFile::Unread { missing: true, .. } => Vec::new(),
        SetFile::Unread { error, .. } => return Ok(refused("bad_set", &error)),
    };
    let default = super::git::repository_of(&place.repo_dir).and_then(|_| origin_default(&place.repo_dir));
    let read = match &default {
        None => History::read(&place.repo_dir, "HEAD", "HEAD"),
        Some(branch) => History::read(&place.repo_dir, &format!("refs/remotes/origin/{branch}"), &format!("origin/{branch}")),
    };
    let result = read.and_then(|h| -> Result<Outcome, Fault> {
        let paths = args.path.clone().unwrap_or_default();
        if let Some(refs) = &args.resolve {
            let covered = h.covered(&cases.iter().map(|c| (c.base.clone(), c.head.clone())).collect::<Vec<_>>())?;
            let mut all_ok = true;
            let mut changes = Vec::new();
            for reference in refs {
                let mut entry = Map::new();
                entry.insert("ref".into(), reference.clone().into());
                match h.resolve(reference)? {
                    Ok(change) => {
                        entry.insert("ok".into(), true.into());
                        entry.insert("value".into(), change.value());
                        entry.insert("in_set".into(), change.commits.iter().any(|c| covered.contains(c)).into());
                    }
                    Err(error) => {
                        all_ok = false;
                        entry.insert("ok".into(), false.into());
                        entry.insert("error".into(), error.into());
                    }
                }
                changes.push(Value::Object(entry));
            }
            return Ok(answer(&h, Vec::new(), vec![("changes", Value::Array(changes))], all_ok));
        }
        if let Some(refs) = &args.trace {
            let mut all_ok = true;
            let mut traces = Vec::new();
            for reference in refs {
                let mut entry = Map::new();
                entry.insert("ref".into(), reference.clone().into());
                let traced = trace(&h, reference, &cases)?;
                all_ok &= traced.get("ok") == Some(&Value::Bool(true));
                entry.extend(traced);
                traces.push(Value::Object(entry));
            }
            return Ok(answer(&h, Vec::new(), vec![("traces", Value::Array(traces))], all_ok));
        }
        if let Some(reference) = &args.controls_for {
            let like = match h.resolve(reference)? {
                Ok(like) => like,
                Err(error) => return Ok(refused("bad_ref", &error)),
            };
            let limit = args.limit.as_deref().map_or(DEFAULT_CONTROLS, |l| l.parse().unwrap_or(DEFAULT_CONTROLS));
            let (found, mut warnings) = controls(&h, &like, &FindOptions { cases: &cases, limit, paths: &paths })?;
            warnings.extend(nothing_in(args.path.as_deref(), found.len()));
            return Ok(answer(&h, warnings, vec![("like", like.value()), ("controls", Value::Array(found))], true));
        }
        let limit = args.limit.as_deref().map_or(DEFAULT_LIMIT, |l| l.parse().unwrap_or(DEFAULT_LIMIT));
        let (found, mut warnings) = candidates(&h, &FindOptions { cases: &cases, limit, paths: &paths }, now_ms)?;
        warnings.extend(nothing_in(args.path.as_deref(), found.len()));
        Ok(answer(&h, warnings, vec![("candidates", Value::Array(found))], true))
    });
    match result {
        Ok(outcome) => Ok(outcome),
        Err(error) if error.is_refusal() => Ok(if error.class == Some("no_history") && default.is_none() {
            refused("no_history", "This repository has no commits yet.")
        } else {
            refused("git_failed", &error.message)
        }),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_name_pull_requests() {
        assert_eq!(pr_number("Fix the thing (#123)"), Some(123));
        assert_eq!(pr_number("Merge pull request #7 from a/b"), Some(7));
        assert_eq!(pr_number("Merged PR 42: thing"), Some(42));
        assert_eq!(pr_number("Fix #12 in text"), None);
    }

    #[test]
    fn fix_words_skip_task_lists() {
        assert!(fix_like("Fix crash on start"));
        assert!(fix_like("hotfix: x"));
        assert!(!fix_like("- [ ] fix later\nAdd feature"));
        assert!(!fix_like("prefix the names"));
    }

    #[test]
    fn hunks_follow_unified_zero_diffs() {
        let diff = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -3 +3,2 @@\n-a\n+b\n+c\n@@ -10,0 +12 @@\n+d\n";
        let (found, skipped) = hunks(diff);
        assert!(!skipped);
        assert_eq!(found.iter().map(|h| (h.start, h.removed, h.added)).collect::<Vec<_>>(), vec![(3, 1, 2), (10, 0, 1)]);
    }
}
