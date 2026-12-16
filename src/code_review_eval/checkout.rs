use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use super::format::{before, dedupe};
use super::git::{git, git_args, literal, repository_of, GitOpts, GitOut};
use super::place::{repo_relative, resolve, within};
use super::process::latin1;
use super::rules::named_files;
use super::schema::{RuleFile, DEFAULT_EVAL_DIR, SHA};
use super::signal::Signal;
use super::Fault;

const CHANGE: &str = "refs/heads/change";
const ORIGIN_MAIN: &str = "refs/remotes/origin/main";
const ATTRIBUTES: &str = "* -text -filter -ident -working-tree-encoding\n";
const BRANCH_CONFIG: &str = "[branch \"change\"]\n\tremote = .\n\tmerge = refs/heads/main\n";
const HISTORY_DEPTH: usize = 5000;
const NO_CHANGE: &str = "base and head hold the same files outside the eval folder, so there is no change to review.";

static CLAUDE_DIR: LazyLock<fancy_regex::Regex> =
    LazyLock::new(|| fancy_regex::Regex::new(r"(?i)/\.claude(?:$|/(?!CLAUDE\.md$|rules(?:$|/)))").expect("claude dir"));

fn refuse(message: impl Into<String>) -> Fault {
    Fault::new(message, "a code review eval case cannot be checked out")
}

fn unreadable_history(out: &GitOut) -> Fault {
    refuse(format!(
        "git can't read all of this case's history in this repository: {} If this is a partial clone, run the eval in a full one.",
        out.stderr.trim()
    ))
}

fn quoted(path: &str) -> String {
    let mut out = String::from("\"");
    for ch in path.chars() {
        if (ch as u32) < 0x20 || ch == '\u{7f}' || ch == '"' || ch == '\\' {
            out.push_str(&format!("\\{:03o}", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out.push('"');
    out
}

fn ids_only(text: &str) -> String {
    text.split('\n').filter(|l| SHA.is_match(l)).map(|l| format!("{l}\n")).collect()
}

fn data_block(command: &str, data: &[u8]) -> Vec<u8> {
    let mut out = super::process::latin1_bytes(&format!("{command}\ndata {}\n", data.len()));
    out.extend_from_slice(data);
    out.push(b'\n');
    out
}

fn clone_path(dir: &Path, rel: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut bytes = dir.as_os_str().as_bytes().to_vec();
        bytes.push(b'/');
        bytes.extend_from_slice(rel);
        PathBuf::from(std::ffi::OsStr::from_bytes(&bytes))
    }
    // Git for Windows prints paths as UTF-8.
    #[cfg(windows)]
    {
        let mut path = dir.as_os_str().to_owned();
        path.push("/");
        path.push(&*String::from_utf8_lossy(rel));
        PathBuf::from(path)
    }
}

struct Commit {
    headers: Vec<Vec<u8>>,
    message: Vec<u8>,
}

fn read_commits(dir: &Path, ids: &[String], opts: &GitOpts<'_>) -> Result<Vec<Commit>, Fault> {
    let input: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let out = git(dir, &["cat-file".into(), "--batch".into()], &GitOpts { input: Some(input.as_bytes()), bytes: true, ..opts.clone() });
    if out.code != 0 {
        return Err(unreadable_history(&out));
    }
    let raw = &out.raw;
    let mut at = 0;
    let mut commits = Vec::new();
    for id in ids {
        let end = raw[at..].iter().position(|b| *b == b'\n').map_or(raw.len(), |p| at + p);
        let header = String::from_utf8_lossy(&raw[at..end]).into_owned();
        let parts: Vec<&str> = header.split(' ').collect();
        if parts.get(1) != Some(&"commit") {
            return Err(refuse(format!(
                "{id} is not a commit in this repository. If the clone is shallow or behind, fetch it (git fetch, or git fetch --unshallow)."
            )));
        }
        let size: usize = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
        let start = end + 1;
        let body = &raw[start.min(raw.len())..(start + size).min(raw.len())];
        at = start + size + 1;
        let split = body.windows(2).position(|w| w == b"\n\n");
        commits.push(match split {
            None => Commit { headers: body.split(|b| *b == b'\n').map(<[u8]>::to_vec).collect(), message: Vec::new() },
            Some(p) => Commit { headers: body[..p].split(|b| *b == b'\n').map(<[u8]>::to_vec).collect(), message: body[p + 2..].to_vec() },
        });
    }
    Ok(commits)
}

fn must(dir: &Path, args: &[&str], opts: &GitOpts<'_>) -> Result<GitOut, Fault> {
    let out = git_args(dir, args, opts);
    if out.code != 0 {
        return Err(Fault::new(format!("git {} failed: {}", args.join(" "), out.stderr.trim()), "git failed in a code review eval"));
    }
    Ok(out)
}

fn rewrite_history(paths: &[String], touching: &std::collections::HashSet<String>, dir: &Path, head: &str, opts: &GitOpts<'_>) -> Result<(Vec<u8>, Vec<(String, Option<String>)>), Fault> {
    let mut outside: Vec<String> = ["diff-tree", "--stdin", "-s", "-r", "--root", "--", "."].iter().map(|a| a.to_string()).collect();
    outside.extend(paths.iter().map(|p| format!(":(exclude,literal){p}")));
    let mut inside: Vec<String> = ["diff-tree", "--stdin", "-s", "-r", "--"].iter().map(|a| a.to_string()).collect();
    inside.extend(paths.iter().map(|p| literal(p)));
    let order = must(dir, &["rev-list", "--reverse", "--topo-order", "--parents", head], opts)?.stdout;
    let mut listed: Vec<String> = touching.iter().cloned().collect();
    listed.push(String::new());
    let input = listed.join("\n");
    let changes_outside = git(dir, &outside, &GitOpts { input: Some(input.as_bytes()), ..opts.clone() });
    if changes_outside.code != 0 {
        return Err(Fault::new(format!("git {} failed: {}", outside.join(" "), changes_outside.stderr.trim()), "git failed in a code review eval"));
    }
    let outside_set: std::collections::HashSet<&str> = changes_outside.stdout.split('\n').collect();
    let mut renamed: Vec<(String, Option<String>)> = Vec::new();
    let get = |renamed: &Vec<(String, Option<String>)>, id: &str| renamed.iter().find(|(k, _)| k == id).map(|(_, v)| v.clone());
    struct Kept {
        commit: String,
        old_parents: Vec<String>,
        parents: Vec<String>,
    }
    let mut kept: Vec<Kept> = Vec::new();
    for line in order.split('\n') {
        let mut parts = line.split(' ');
        let commit = parts.next().unwrap_or("").to_string();
        let old: Vec<String> = parts.map(str::to_string).collect();
        if !touching.contains(&commit) && !old.iter().any(|p| get(&renamed, p).is_some()) {
            continue;
        }
        let parents: Vec<String> = dedupe(old.iter().filter_map(|p| match get(&renamed, p) {
            Some(mapped) => mapped,
            None => Some(p.clone()),
        }));
        if touching.contains(&commit) && old.len() < 2 && !outside_set.contains(commit.as_str()) {
            renamed.push((commit, parents.first().cloned()));
        } else {
            kept.push(Kept { commit: commit.clone(), old_parents: old, parents });
            renamed.push((commit, Some(format!(":{}", kept.len()))));
        }
    }
    let mut by_parent: Vec<Vec<String>> = Vec::new();
    for k in kept.iter().filter(|k| k.old_parents.len() > 1) {
        for (index, parent) in k.old_parents.iter().enumerate() {
            if by_parent.len() <= index {
                by_parent.resize(index + 1, Vec::new());
            }
            by_parent[index].push(format!("{} {parent}\n", k.commit));
        }
    }
    let ids: Vec<String> = kept.iter().map(|k| k.commit.clone()).collect();
    let read = read_commits(dir, &ids, opts)?;
    let mut only_inside: std::collections::HashSet<String> = std::collections::HashSet::new();
    for group in &by_parent {
        let input = group.concat();
        let run = |args: &Vec<String>| -> Result<String, Fault> {
            let out = git(dir, args, &GitOpts { input: Some(input.as_bytes()), ..opts.clone() });
            if out.code != 0 {
                return Err(Fault::new(format!("git {} failed: {}", args.join(" "), out.stderr.trim()), "git failed in a code review eval"));
            }
            Ok(out.stdout)
        };
        let out_side = run(&outside)?;
        let in_side = run(&inside)?;
        let seen: std::collections::HashSet<&str> = out_side.split('\n').collect();
        only_inside.extend(in_side.split('\n').filter(|l| !seen.contains(l)).map(str::to_string));
    }
    let mut commands = Vec::new();
    for (q, k) in kept.iter().enumerate() {
        let Commit { headers, message } = read.get(q).map(|c| Commit { headers: c.headers.clone(), message: c.message.clone() }).unwrap_or(Commit { headers: Vec::new(), message: Vec::new() });
        let older = k.old_parents.is_empty() && headers.iter().any(|h| h.starts_with(b"parent "));
        let mut lines = vec![format!("reset {CHANGE}"), format!("commit {CHANGE}"), format!("mark :{}", q + 1)];
        for prefix in ["author ", "committer ", "encoding "] {
            if let Some(h) = headers.iter().find(|h| h.starts_with(prefix.as_bytes())) {
                lines.push(latin1(h));
            }
        }
        let text: Vec<u8> = if older {
            b"Older history\n".to_vec()
        } else if only_inside.contains(&k.commit) {
            b"Merge\n".to_vec()
        } else if touching.contains(&k.commit) && k.old_parents.len() < 2 {
            b"Change\n".to_vec()
        } else {
            message
        };
        commands.extend(data_block(&lines.join("\n"), &text));
        let tree = headers.first().map(|h| latin1(&h[5.min(h.len())..])).unwrap_or_else(|| "undefined".into());
        let mut tail: Vec<String> = k.parents.iter().enumerate().map(|(i, p)| format!("{} {p}", if i == 0 { "from" } else { "merge" })).collect();
        tail.push(format!("M 040000 {tree} \"\""));
        tail.extend(paths.iter().map(|p| format!("D {}", quoted(p))));
        tail.push(String::new());
        commands.extend(super::process::latin1_bytes(&tail.join("\n")));
    }
    Ok((commands, renamed))
}

fn history_floor(dir: &Path, base: &str, head: &str, opts: &GitOpts<'_>) -> String {
    let skip = format!("--skip={HISTORY_DEPTH}");
    let out = git_args(dir, &["rev-list", "--first-parent", "--max-count=1", &skip, base], opts);
    let cut = out.stdout.trim().to_string();
    if out.code != 0 || !SHA.is_match(&cut) {
        return String::new();
    }
    let boundary = git_args(dir, &["rev-list", "--boundary", head, &format!("^{cut}")], opts);
    if boundary.code != 0 {
        return String::new();
    }
    boundary.stdout.split_inclusive('\n').filter(|l| l.starts_with('-') && l.ends_with('\n')).map(|l| l.replace('-', "")).collect()
}

fn remove_path(dir: &Path, rel: &[u8]) -> Result<(), Fault> {
    let parent = match rel.iter().rposition(|b| *b == b'/') {
        Some(at) => clone_path(dir, &rel[..at]),
        None => dir.to_path_buf(),
    };
    match crate::platform::canonicalize(&parent) {
        Ok(real) => {
            if !within(dir, &real, true) {
                return Err(refuse(
                    "This commit can't be checked out safely: one of its paths runs through a link that leads out of the clone. Leave this case out.",
                ));
            }
        }
        Err(error) if matches!(crate::platform::errno(&error), Some(libc::ENOENT | libc::ENOTDIR)) => return Ok(()),
        Err(error) => return Err(Fault::plain(error.to_string())),
    }
    let target = clone_path(dir, rel);
    let removed = match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&target),
        Ok(_) => std::fs::remove_file(&target),
        Err(error) => Err(error),
    };
    match removed {
        Ok(()) => Ok(()),
        Err(error) if matches!(crate::platform::errno(&error), Some(libc::ENOENT | libc::ENOTDIR)) => Ok(()),
        Err(error) => Err(Fault::plain(error.to_string())),
    }
}

fn strip_checkout(dir: &Path, head: &str, signal: &Signal) -> Result<(), Fault> {
    let opts = GitOpts { bytes: true, signal: Some(signal), ..GitOpts::default() };
    let listed = must(dir, &["ls-tree", "-r", "-z", head], &opts)?.raw;
    let entries: Vec<&[u8]> = listed.split(|b| *b == 0).collect();
    let is_link = |e: &&[u8]| e.starts_with(b"120000 ");
    let path_of = |e: &[u8]| -> Vec<u8> { e.iter().position(|b| *b == b'\t').map_or(Vec::new(), |t| e[t + 1..].to_vec()) };
    let ignorable = |c: char| matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}');
    let real_dir = crate::platform::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    for entry in entries.iter().filter(|e| is_link(e)).chain(entries.iter().filter(|e| !is_link(e))) {
        let rel = path_of(entry);
        let shown: String = String::from_utf8_lossy(&rel).chars().filter(|c| !ignorable(*c)).collect();
        let hidden = CLAUDE_DIR.is_match(&format!("/{shown}")).unwrap_or(false);
        let outward = is_link(entry) && !crate::platform::canonicalize(clone_path(dir, &rel)).is_ok_and(|real| within(&real_dir, &real, false));
        if hidden || outward {
            remove_path(dir, &rel)?;
        }
    }
    static NESTED: LazyLock<regex::bytes::Regex> = LazyLock::new(|| regex::bytes::Regex::new(r"(?i)/\.claude/").expect("nested claude"));
    let mut folders: Vec<Vec<u8>> = vec![b".claude".to_vec()];
    for entry in &entries {
        let tab = entry.iter().position(|b| *b == b'\t').map_or(0, |t| t + 1);
        for found in NESTED.find_iter(entry) {
            folders.push(entry[tab..found.end() - 1].to_vec());
        }
    }
    for folder in dedupe(folders) {
        let Ok(children) = std::fs::read_dir(clone_path(dir, &folder)) else { continue };
        for child in children.flatten() {
            let name = child.file_name();
            let name = name.as_encoded_bytes();
            if CLAUDE_DIR.is_match(&format!("/.claude/{}", latin1(name))).unwrap_or(false) {
                let mut rel = folder.clone();
                rel.push(b'/');
                rel.extend_from_slice(name);
                remove_path(dir, &rel)?;
            }
        }
    }
    let gone = must(dir, &["diff-files", "--name-only", "-z", "--ignore-submodules=dirty"], &opts)?.raw;
    if !gone.is_empty() {
        must(dir, &["update-index", "--skip-worktree", "-z", "--stdin"], &GitOpts { input: Some(&gone), signal: Some(signal), ..GitOpts::default() })?;
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct Checkout {
    pub(crate) dir: PathBuf,
    pub(crate) base: String,
    pub(crate) head: String,
    pub(crate) rules_commit: String,
    pub(crate) review_md_committed: bool,
    pub(crate) root: PathBuf,
}

impl Checkout {
    pub(crate) fn dispose(&self) -> std::io::Result<()> {
        std::fs::remove_dir_all(&self.root)
    }
}

pub(crate) struct CheckoutRequest<'a> {
    pub(crate) repo_dir: &'a Path,
    pub(crate) eval_dir: &'a Path,
    pub(crate) base: &'a str,
    pub(crate) head: &'a str,
    pub(crate) rules: &'a [RuleFile],
    pub(crate) tmp_root: &'a Path,
    pub(crate) signal: &'a Signal,
}

pub(crate) fn prepare(request: &CheckoutRequest<'_>) -> Result<Checkout, Fault> {
    let (base, head) = (request.base, request.head);
    if !SHA.is_match(base) || !SHA.is_match(head) {
        return Err(refuse("base and head must each be a full commit SHA, in lower case."));
    }
    static RULE_NAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[\w.-]+$").expect("rule name"));
    if request.rules.iter().any(|r| !RULE_NAME.is_match(&r.path)) {
        return Err(refuse(format!(
            "A rule file must lie in the top folder and have a name of letters, digits, \".\", \"_\" or \"-\": {}.",
            request.rules.iter().map(|r| r.path.clone()).collect::<Vec<_>>().join(", ")
        )));
    }
    let repo = repository_of(request.repo_dir);
    let Some((repo, tree)) = repo.and_then(|r| r.work_tree.clone().map(|t| (r, t))) else {
        return Err(refuse(format!("{} is not the top folder of a git working copy.", request.repo_dir.display())));
    };
    let eval = resolve(request.repo_dir, &request.eval_dir.to_string_lossy());
    let real_eval = crate::platform::canonicalize(&eval).unwrap_or_else(|_| eval.clone());
    let lexical_repo = resolve(request.repo_dir, ".");
    let spellings: Vec<String> = dedupe(
        [
            Some(DEFAULT_EVAL_DIR.to_string()),
            repo_relative(&lexical_repo, &eval),
            repo_relative(&tree, &eval),
            repo_relative(&tree, &real_eval),
        ]
        .into_iter()
        .flatten(),
    );
    if spellings.iter().any(String::is_empty) {
        return Err(refuse("The eval folder can't be the repository's top folder."));
    }
    let tmp_root = crate::platform::canonicalize(request.tmp_root).map_err(|error| Fault::plain(error.to_string()))?;
    let holder = crate::plugin_eval::trust::make_temp_dir(&tmp_root, "src-").map_err(|error| Fault::plain(error.to_string()))?;
    let built = build(request, &repo, &tree, &spellings, &holder, base, head);
    if built.is_err() {
        let _ = std::fs::remove_dir_all(&holder);
    }
    built
}

fn build(
    request: &CheckoutRequest<'_>,
    repo: &super::git::Repository,
    tree: &Path,
    spellings: &[String],
    holder: &Path,
    base: &str,
    head: &str,
) -> Result<Checkout, Fault> {
    static UNSAFE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[^\w.-]+").expect("unsafe"));
    static LEAD: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[.-]+").expect("lead"));
    let io = |error: std::io::Error| Fault::plain(error.to_string());
    let name = tree.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = LEAD.replace(&UNSAFE.replace_all(&name, "-"), "").into_owned();
    let dir = holder.join(if name.is_empty() { "repo".into() } else { name });
    let git_dir = dir.join(".git");
    let objects = holder.join(".objects");
    let marks = holder.join(".marks");
    std::fs::create_dir(&dir).map_err(io)?;
    std::fs::create_dir(&objects).map_err(io)?;
    let signal = request.signal;
    let git_dir_text = git_dir.to_string_lossy().into_owned();
    must(
        &dir,
        &["init", "--quiet", "--template=", "--initial-branch=change", &format!("--object-format={}", if head.len() == 64 { "sha256" } else { "sha1" })],
        &GitOpts { env: vec![("GIT_DIR".into(), git_dir_text.clone()), ("GIT_COMMON_DIR".into(), git_dir_text)], signal: Some(signal), ..GitOpts::default() },
    )?;
    let alternates = quoted(&repo.common_dir.join("objects").to_string_lossy());
    let with_alternates = GitOpts { env: vec![("GIT_ALTERNATE_OBJECT_DIRECTORIES".into(), alternates.clone())], signal: Some(signal), ..GitOpts::default() };
    let shallow_file = git_dir.join("shallow");
    let shallow = ids_only(&std::fs::read_to_string(repo.common_dir.join("shallow")).unwrap_or_default());
    if !shallow.is_empty() {
        std::fs::write(&shallow_file, &shallow).map_err(io)?;
    }
    let grafts = format!("{shallow}{}", history_floor(&dir, base, head, &with_alternates));
    if grafts != shallow {
        std::fs::write(&shallow_file, &grafts).map_err(io)?;
    }
    let ends = read_commits(&dir, &[base.to_string(), head.to_string()], &with_alternates);
    let ancestor = git_args(&dir, &["merge-base", "--is-ancestor", base, head], &with_alternates);
    let mut touching_args: Vec<String> = ["rev-list", "--full-history", head, "--"].iter().map(|a| a.to_string()).collect();
    touching_args.extend(spellings.iter().map(|s| literal(s)));
    let touching_out = git(&dir, &touching_args, &with_alternates);
    let top = git_args(&dir, &["ls-tree", "-z", base], &with_alternates);
    let all = git_args(&dir, &["-c", "core.quotePath=true", "ls-tree", "-r", "--name-only", base], &with_alternates);
    let ends = ends?;
    if ancestor.exit_code == Some(1) {
        return Err(refuse(format!(
            "base {base} is not an ancestor of head {head}.{}",
            if shallow.is_empty() { "" } else { " This clone is shallow, so its history may stop short of base. Run git fetch --unshallow." }
        )));
    }
    if let Some(failed) = [&ancestor, &touching_out, &top, &all].into_iter().find(|o| o.code != 0) {
        return Err(unreadable_history(failed));
    }
    let touching: std::collections::HashSet<String> = touching_out.stdout.split('\n').filter(|l| !l.is_empty()).map(str::to_string).collect();
    let (commands, renamed) = if touching.is_empty() { (Vec::new(), Vec::new()) } else { rewrite_history(spellings, &touching, &dir, head, &with_alternates)? };
    let mapped = |id: &str| -> Option<String> {
        match renamed.iter().find(|(k, _)| k == id) {
            Some((_, v)) => v.clone(),
            None => Some(id.to_string()),
        }
    };
    let (new_base, new_head) = (mapped(base), mapped(head));
    let Some(new_head) = new_head.filter(|h| Some(h) != new_base.as_ref()) else {
        return Err(refuse(NO_CHANGE));
    };
    let Some(new_base) = new_base else {
        return Err(refuse(format!("base {base} and the commits before it hold only the eval folder. Pick a later base.")));
    };
    let named = named_files(request.rules.first().map_or("", |r| r.text.as_str()));
    static FOLDER_REVIEW: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"(?i)/review\.md"?$"#).expect("folder review"));
    let mut doomed: Vec<String> = top
        .stdout
        .split('\0')
        .filter(|e| !e.starts_with("040000 "))
        .map(|e| e.find('\t').map_or(String::new(), |t| e[t + 1..].to_string()))
        .filter(|p| p.to_lowercase() == "review.md" || named.contains(p))
        .collect();
    doomed.extend(all.stdout.split('\n').filter(|p| FOLDER_REVIEW.is_match(p) && !spellings.iter().any(|s| p.starts_with(&format!("{s}/")))).map(str::to_string));
    let rules_mark = format!(":{}", renamed.len() + 1);
    let rules_ref = if request.rules.len() + doomed.len() == 0 { new_base.clone() } else { rules_mark.clone() };
    let mut input = commands;
    if rules_ref == rules_mark {
        let committer = ends.first().and_then(|c| c.headers.iter().find(|h| h.starts_with(b"committer "))).map(|h| latin1(h));
        let mut head_lines = vec![format!("reset {ORIGIN_MAIN}"), format!("commit {ORIGIN_MAIN}"), format!("mark {rules_mark}")];
        head_lines.push(committer.unwrap_or_default());
        input.extend(data_block(&head_lines.join("\n"), b"Update REVIEW.md\n"));
        let mut tail = vec![format!("from {new_base}")];
        tail.extend(doomed.iter().map(|p| format!("D {p}")));
        tail.push(String::new());
        input.extend(super::process::latin1_bytes(&tail.join("\n")));
        for rule in request.rules {
            input.extend(data_block(&format!("M 100644 inline {}", rule.path), rule.text.as_bytes()));
        }
    }
    input.extend(
        [format!("reset {CHANGE}"), format!("from {new_head}"), format!("reset {ORIGIN_MAIN}"), format!("from {rules_ref}"), "reset refs/heads/main".into(), format!("from {rules_ref}"), String::new()]
            .join("\n")
            .into_bytes(),
    );
    let mut import_env = with_alternates.env.clone();
    import_env.push(("GIT_OBJECT_DIRECTORY".into(), objects.to_string_lossy().into_owned()));
    let imported = git_args(
        &dir,
        &["-c", "core.ignoreCase=false", "fast-import", "--quiet", "--force", "--date-format=raw-permissive", &format!("--export-marks={}", marks.display())],
        &GitOpts { env: import_env, input: Some(&input), signal: Some(signal), ..GitOpts::default() },
    );
    if imported.code != 0 {
        return Err(refuse(format!(
            "git can't write this case's commits for the clone, so leave this case out. {}",
            before(&imported.stderr, "\n")
        )));
    }
    static MARK: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?m)^(:[0-9]+) (\w+)$").expect("mark"));
    let marks_text = std::fs::read_to_string(&marks).map_err(io)?;
    let marked = |name: &str| MARK.captures_iter(&marks_text).find(|c| &c[1] == name).map_or(name.to_string(), |c| c[2].to_string());
    let (base_id, head_id, rules_id) = (marked(&new_base), marked(&new_head), marked(&rules_ref));
    let both = GitOpts {
        env: vec![("GIT_ALTERNATE_OBJECT_DIRECTORIES".into(), [alternates, quoted(&objects.to_string_lossy())].join(":"))],
        signal: Some(signal),
        ..GitOpts::default()
    };
    let pack_input = format!("{head_id}\n{rules_id}\n");
    let pack_path = git_dir.join("objects").join("pack").join("pack");
    let packed = git_args(
        &dir,
        &["pack-objects", "--revs", "--quiet", "--window=0", "--delta-base-offset", &pack_path.to_string_lossy()],
        &GitOpts { input: Some(pack_input.as_bytes()), ..both.clone() },
    );
    let same = git_args(&dir, &["diff-tree", "--quiet", &base_id, &head_id], &both);
    if same.exit_code == Some(0) {
        return Err(refuse(NO_CHANGE));
    }
    if packed.code != 0 {
        return Err(unreadable_history(&packed));
    }
    let _ = std::fs::remove_dir_all(&objects);
    let _ = std::fs::remove_file(&marks);
    std::fs::create_dir_all(git_dir.join("info")).map_err(io)?;
    if !grafts.is_empty() {
        let found = must(&dir, &["cat-file", "--batch-check=%(objectname)"], &GitOpts { input: Some(grafts.as_bytes()), signal: Some(signal), ..GitOpts::default() })?;
        let kept = ids_only(&found.stdout);
        if kept.is_empty() {
            let _ = std::fs::remove_file(&shallow_file);
        } else {
            std::fs::write(&shallow_file, kept).map_err(io)?;
        }
    }
    std::fs::write(git_dir.join("info").join("attributes"), ATTRIBUTES).map_err(io)?;
    {
        use std::io::Write;
        let mut config = std::fs::OpenOptions::new().append(true).create(true).open(git_dir.join("config")).map_err(io)?;
        config.write_all(BRANCH_CONFIG.as_bytes()).map_err(io)?;
    }
    let plain = GitOpts { signal: Some(signal), ..GitOpts::default() };
    must(&dir, &["read-tree", "--reset", "-u", &head_id], &plain)?;
    must(&dir, &["symbolic-ref", "refs/remotes/origin/HEAD", ORIGIN_MAIN], &plain)?;
    strip_checkout(&dir, &head_id, signal)?;
    Ok(Checkout { dir, base: base_id, head: head_id, rules_commit: rules_id, review_md_committed: !request.rules.is_empty(), root: holder.to_path_buf() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_import_quotes_control_characters() {
        assert_eq!(quoted("a\"b\\c\nd"), "\"a\\042b\\134c\\012d\"");
    }
}
