use std::path::Path;

use super::cases_file::{rewrite, write_cases, REWRITTEN};
use super::format::{clip, dedupe, list_and, shell_quote, words};
use super::git::{git_args, literal, GitOpts};
use super::place::{inside_repo, read_plain, repo_relative, FsError, Place, MAX_MIB};
use super::schema::{cases_unknown, label_schema, read_cases, Case, Label, Review, CASES_FILE, CONFIG_FILE, FORMAT_VERSION, TARGET};
use super::scores::{comment_id, drawn_by_hash, extras, last_whole, sample, scores, Size};
use super::{load_set, refused, Outcome};

const GITIGNORE: &str = ".gitignore";
const IGNORED: [&str; 2] = ["results/", "*-evals.zip"];

fn templates() -> [(&'static str, String); 3] {
    [
        (
            CONFIG_FILE,
            format!(
                "version: {FORMAT_VERSION}               # format version\ntarget: {TARGET}  # what the set tests\nreps: 3                  # reviews per case\nreview:                  # passed to the reviewer\n  level: high            # effort: medium, high, xhigh or max\n  max_findings: default  # a number, all, or default for that level\n"
            ),
        ),
        (CASES_FILE, "cases: []\n".to_string()),
        (GITIGNORE, IGNORED.iter().map(|line| format!("{line}\n")).collect()),
    ]
}

struct Made {
    created: Vec<String>,
    added_to_gitignore: Vec<String>,
}

fn create_new(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use crate::platform::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o666).custom_flags(crate::platform::O_NOFOLLOW).open(path)?;
    file.write_all(text.as_bytes())
}

fn make_folder(place: &Place) -> Result<Made, String> {
    let dir = &place.eval_dir;
    if let Err(error) = std::fs::create_dir_all(dir) {
        return Err(format!("{} could not be made {}", dir.display(), FsError::io(&error, "mkdir", dir).because()));
    }
    let mut created = Vec::new();
    let mut at = dir.to_path_buf();
    let attempt = (|| -> Result<Vec<String>, FsError> {
        for (name, text) in templates() {
            at = dir.join(name);
            match create_new(&at, &text) {
                Ok(()) => created.push(name.to_string()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(FsError::io(&error, "open", &at)),
            }
        }
        if created.iter().any(|name| name == GITIGNORE) {
            return Ok(Vec::new());
        }
        let meta = std::fs::symlink_metadata(&at).map_err(|error| FsError::io(&error, "lstat", &at))?;
        if meta.file_type().is_symlink() {
            return Err(FsError::plain("it is a link: replace it with a plain file"));
        }
        let real = inside_repo(&place.repo_dir, &at)?;
        let text = read_plain(&real, MAX_MIB)?;
        let missing: Vec<String> = IGNORED.iter().filter(|line| !text.split('\n').any(|held| held.trim() == **line)).map(|l| l.to_string()).collect();
        if !missing.is_empty() {
            use std::io::Write;
            use crate::platform::{MetadataExt, OpenOptionsExt};
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .custom_flags(crate::platform::O_NOFOLLOW)
                .open(&real)
                .map_err(|error| FsError::io(&error, "open", &real))?;
            if crate::platform::fstat(&file).map_err(|error| FsError::io(&error, "fstat", &real))?.nlink() > 1 {
                return Err(FsError::plain("it has another name too: replace it with a plain file of its own"));
            }
            let lead = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
            file.write_all(format!("{lead}{}\n", missing.join("\n")).as_bytes()).map_err(|error| FsError::io(&error, "write", &real))?;
        }
        Ok(missing)
    })();
    match attempt {
        Ok(added) => Ok(Made { created, added_to_gitignore: added }),
        Err(error) => Err(format!("{} could not be written {}", at.display(), error.because())),
    }
}

fn offered_cases(text: &str, name: &str) -> Result<Vec<Case>, Vec<String>> {
    let cases = read_cases(text, name)?;
    if cases.is_empty() {
        return Err(vec![format!("{name}: holds no cases")]);
    }
    let unknown = cases_unknown(text, &cases);
    if !unknown.is_empty() {
        return Err(vec![format!("{name}: unknown key: {unknown}. Check the spelling")]);
    }
    let problems: Vec<String> = cases
        .iter()
        .flat_map(|case| {
            let mut out = Vec::new();
            if case.split.is_some() {
                out.push("leave split out. The test cases are drawn by chance");
            }
            if case.labels.is_some() {
                out.push("leave labels out. They are given to the comments of a run");
            }
            out.into_iter().map(move |why| format!("{name}: case \"{}\": {why}", case.name))
        })
        .collect();
    if problems.is_empty() { Ok(cases) } else { Err(problems) }
}

fn merge_cases(set: &[Case], offered: &[Case], name: &str) -> Result<Vec<Case>, Vec<String>> {
    let mut out = set.to_vec();
    let mut errors = Vec::new();
    let has_tests = set.iter().any(Case::is_test);
    for case in offered {
        let held = set.iter().position(|c| c.same_change(case));
        let lead = format!("{name}: case \"{}\":", case.name);
        if set.iter().enumerate().any(|(i, c)| c.name == case.name && Some(i) != held) {
            errors.push(format!("{lead} the set already has a case of this name"));
        }
        let Some(at) = held else {
            out.push(if has_tests && drawn_by_hash(case) { Case { split: Some("test".into()), ..case.clone() } } else { case.clone() });
            continue;
        };
        let was = &set[at];
        let new: Vec<_> = case
            .expected_findings
            .iter()
            .filter(|f| !was.expected_findings.iter().any(|m| m.file == f.file && m.line == f.line && m.summary == f.summary))
            .cloned()
            .collect();
        let sources = dedupe([was, case].iter().flat_map(|c| c.source.as_deref().map(|s| s.trim().split("; ").map(str::to_string).collect::<Vec<_>>()).unwrap_or_default()))
            .join("; ");
        if new.is_empty() && sources == was.source.as_deref().map_or("", str::trim) {
            errors.push(format!("{lead} adds no new finding or source to the case with this base and head"));
        }
        let mut merged = was.clone();
        merged.expected_findings.extend(new);
        if !sources.is_empty() {
            merged.source = Some(sources);
        }
        out[at] = merged;
    }
    if errors.is_empty() { Ok(out) } else { Err(errors) }
}

fn check_commits(repo: &Path, offered: &[Case], set: &[Case], name: &str) -> Vec<String> {
    let asked: Vec<String> = offered
        .iter()
        .flat_map(|c| {
            let mut names = vec![format!("{}^{{commit}}", c.base), format!("{}^{{commit}}", c.head)];
            names.extend(c.expected_findings.iter().flat_map(|f| [format!("{}:{}", c.head, f.file), format!("{}:{}", c.base, f.file)]));
            names
        })
        .collect();
    let input = format!("{}\n", asked.join("\n"));
    let answer = git_args(repo, &["cat-file", "--batch-check"], &GitOpts { input: Some(input.as_bytes()), ..GitOpts::default() });
    static FOUND: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[0-9a-f]+ \w+ \d+$").expect("found"));
    let lines: Vec<&str> = answer.stdout.split('\n').collect();
    let missing: Vec<&String> = asked.iter().enumerate().filter(|(i, _)| !FOUND.is_match(lines.get(*i).copied().unwrap_or(""))).map(|(_, n)| n).collect();
    let gone = |key: String| missing.iter().any(|m| **m == key);
    offered
        .iter()
        .flat_map(|case| {
            let (base, head) = (&case.base, &case.head);
            let not_commits: Vec<String> = [("base", base), ("head", head)]
                .iter()
                .filter(|(_, sha)| gone(format!("{sha}^{{commit}}")))
                .map(|(which, _)| format!("{which} is not a commit in this repo"))
                .collect();
            let problems = if !not_commits.is_empty() {
                not_commits
            } else {
                let ancestor = git_args(repo, &["merge-base", "--is-ancestor", base, head], &GitOpts::default()).code;
                let range = format!("{base}..{head}");
                let log = git_args(repo, &["log", "--first-parent", "--format=%P%x00%s", &range], &GitOpts::default()).stdout;
                let commits: Vec<Vec<String>> = log.split('\n').filter(|l| !l.is_empty()).map(|l| l.split('\0').map(str::to_string).collect()).collect();
                let parents_of = |row: Option<&Vec<String>>| super::format::before(row.and_then(|r| r.first()).map_or("", String::as_str), " ").to_string();
                let one = parents_of(commits.last()) == *base
                    && (commits.len() == 1
                        || commits.iter().all(|r| !r.first().is_some_and(|p| p.contains(' ')))
                            && dedupe(commits.iter().filter_map(|r| r.get(1).and_then(|s| super::find::pr_number(s)))).len() < 2);
                let mut out = Vec::new();
                if ancestor != 0 {
                    out.push("base is not an ancestor of head".to_string());
                } else if !one && !set.iter().any(|c| c.same_change(case)) {
                    out.push(format!(
                        "base to head holds more than one change. The commit below head is {}. Take base and head from \"find --resolve\". If it is one pull request all the same, a person can add it to {CASES_FILE} by hand",
                        parents_of(commits.first())
                    ));
                }
                out.extend(
                    case.expected_findings
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| gone(format!("{head}:{}", f.file)) && gone(format!("{base}:{}", f.file)))
                        .map(|(z, _)| format!("expected finding {}: file is in neither head nor base", z + 1)),
                );
                out
            };
            problems.into_iter().map(move |why| format!("{name}: case \"{}\": {why}", case.name))
        })
        .collect()
}

fn bad_cases(errors: Vec<String>) -> Outcome {
    let mut lines = errors;
    lines.push("No case was saved.".into());
    refused("bad_cases", &lines.join("\n"))
}

pub(crate) type CasesReader<'a> = &'a mut dyn FnMut(&str) -> Result<String, String>;

pub(crate) fn init(place: &Place, add_cases: Option<&str>, read: CasesReader<'_>) -> Outcome {
    let shown = match add_cases {
        None | Some("-") => "stdin".to_string(),
        Some(path) => path.to_string(),
    };
    let mut offered = Vec::new();
    if let Some(source) = add_cases {
        let text = match read(source) {
            Ok(text) => text,
            Err(error) => return refused("input_unreadable", &format!("{shown} could not be read ({error}). No case was saved.")),
        };
        offered = match offered_cases(&text, &shown) {
            Ok(cases) => cases,
            Err(errors) => return bad_cases(errors),
        };
        let held = super::read_set(place).map(|set| set.cases).unwrap_or_default();
        let problems = check_commits(&place.repo_dir, &offered, &held, &shown);
        if !problems.is_empty() {
            return bad_cases(problems);
        }
    }
    let made = match make_folder(place) {
        Ok(made) => made,
        Err(error) => return refused("not_written", &format!("{error}.")),
    };
    let set = match super::read_set(place) {
        Ok(set) => set,
        Err(errors) => return refused("bad_set", &errors.join("\n")),
    };
    let merged = match merge_cases(&set.cases, &offered, &shown) {
        Ok(merged) => merged,
        Err(errors) => return bad_cases(errors),
    };
    let mut rewritten = false;
    if !offered.is_empty() {
        let out = rewrite(&set.cases_text, &merged);
        if let Err(error) = write_cases(place, &out.text) {
            return refused(
                "not_written",
                &format!("{} could not be written {}. No case was saved.", place.eval_dir.join(CASES_FILE).display(), error.because()),
            );
        }
        rewritten = !out.kept_layout;
    }
    let size = Size::of(&merged, set.config.reps);
    let saved = merged.len() - set.cases.len();
    let grown = offered.len() - saved;
    let count_findings = |cases: &[Case]| cases.iter().map(|c| c.expected_findings.len()).sum::<usize>();
    let new_findings = count_findings(&merged[..set.cases.len()]) - count_findings(&set.cases);
    let (runs, _) = super::store::runs(&place.eval_dir);
    let sampled = match last_whole(&runs) {
        Some(run) if run.cases.len() < run.set_cases => sample(&merged, run.cases.len()),
        _ => merged.clone(),
    };
    let left_out = offered.iter().filter(|c| !sampled.iter().any(|s| s.head == c.head)).count();
    let lines: Vec<String> = if !offered.is_empty() {
        let mut lines = Vec::new();
        if grown > 0 {
            lines.push(format!(
                "Added {} to {}.",
                if new_findings > 0 { format!("{new_findings} {}", words(new_findings, "finding")) } else { "the source".into() },
                if grown == 1 { "a saved case".to_string() } else { format!("{grown} saved cases") }
            ));
        }
        lines.push(format!(
            "{}The set now has {}.",
            if saved > 0 { format!("Saved {saved} {}. ", words(saved, "case")) } else { String::new() },
            size.kinds()
        ));
        if rewritten {
            lines.push(REWRITTEN.into());
        }
        lines.push(format!("One run takes {}.", size.text));
        if left_out > 0 {
            lines.push(format!("run --sample {} leaves out {left_out} of the cases that you just saved.", sampled.len()));
        }
        lines
    } else {
        let mut lines = Vec::new();
        if !made.created.is_empty() {
            lines.push(format!("Created {} in {}.", list_and(&made.created), place.eval_dir.display()));
        }
        if !made.added_to_gitignore.is_empty() {
            lines.push(format!("Added {} to .gitignore in {}.", made.added_to_gitignore.join(" and "), place.eval_dir.display()));
        }
        lines
    };
    let ignored = match repo_relative(&place.repo_dir, &place.eval_dir) {
        Some(rel) => {
            let out = git_args(
                &place.repo_dir,
                &["ls-files", "--cached", "--others", "--exclude-standard", "--", &literal(&format!("{rel}/{CASES_FILE}"))],
                &GitOpts::default(),
            );
            if out.code == 0 && out.stdout.is_empty() {
                let add: Vec<String> = ["git", "add", "-f"]
                    .iter()
                    .map(|w| w.to_string())
                    .chain([CASES_FILE, CONFIG_FILE, GITIGNORE].iter().map(|name| format!("{rel}/{name}")))
                    .collect();
                format!("Git ignores this eval set, so a commit would leave it out. To share it, run this in the repo's top folder: {}\n", shell_quote(&add))
            } else {
                String::new()
            }
        }
        None => String::new(),
    };
    let body = if lines.is_empty() { format!("Nothing to do: {} is set up already.", place.eval_dir.display()) } else { lines.join("\n") };
    Outcome::Done(format!("{body}\n{ignored}"))
}

pub(crate) fn read_offered(cwd: &Path, source: &str) -> Result<String, String> {
    if source == "-" {
        use std::io::Read;
        let cap = MAX_MIB * 1024 * 1024;
        let mut bytes = Vec::new();
        std::io::stdin().take(cap + 1).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
        if bytes.len() as u64 > cap {
            return Err("it is too large".into());
        }
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    let path = super::place::resolve(cwd, source);
    let real = crate::platform::canonicalize(&path).map_err(|error| FsError::io(&error, "realpath", &path).message)?;
    read_plain(&real, MAX_MIB).map_err(|error| error.message)
}

pub(crate) fn label(place: &Place, answer: &str, ids: &[String]) -> Outcome {
    if !super::schema::ANSWERS.contains(&answer) {
        return refused("bad_usage", "The answer must be real or not_worth_raising.");
    }
    let set = match load_set(place) {
        Ok(set) => set,
        Err(outcome) => return outcome,
    };
    let (runs, _) = super::store::runs(&place.eval_dir);
    let run = last_whole(&runs);
    struct Picked {
        case: String,
        file: String,
        id: String,
        line: Option<f64>,
        summary: String,
    }
    let picked: Vec<Picked> = run
        .map(|run| extras(run, &set.cases))
        .unwrap_or_default()
        .into_iter()
        .flat_map(|extra| {
            extra
                .comments
                .into_iter()
                .map(move |c| Picked { case: extra.case.clone(), file: extra.file.clone(), id: c.id, line: c.line, summary: c.summary })
        })
        .filter(|p| ids.contains(&p.id))
        .collect();
    let first = picked.iter().find(|p| Some(&p.id) == ids.first());
    let (Some(run), Some(first)) = (run, first) else {
        let missing = ids.iter().find(|id| !picked.iter().any(|p| &p.id == *id)).cloned().unwrap_or_default();
        return refused("no_such_comment", &format!("No comment that waits for a label has the id {missing}. \"show --extras\" lists them. Ids change with each run."));
    };
    if picked.len() < dedupe(ids.iter().cloned()).len() {
        let missing = ids.iter().find(|id| !picked.iter().any(|p| &p.id == *id)).cloned().unwrap_or_default();
        return refused("no_such_comment", &format!("No comment that waits for a label has the id {missing}. \"show --extras\" lists them. Ids change with each run."));
    }
    if picked.iter().any(|p| p.case != first.case) {
        return refused("bad_usage", "One label is for one case. Label the comments of each case on their own.");
    }
    let candidate = serde_json::json!({
        "answer": answer,
        "file": first.file,
        "line": first.line.map_or(serde_json::Value::Null, super::format::num),
        "summary": clip(&first.summary, 300),
    });
    let Ok(parsed) = label_schema().parse(&candidate) else {
        return refused(
            "bad_label",
            "This comment can't be saved as a label: its file is not a plain path in the repo, its line is not a line number, or its summary is empty. Nothing was saved. Put the id of another comment that makes the same point first, or leave this one.",
        );
    };
    let new_label = Label::read(parsed.as_object().expect("an object"));
    let base_head = run.cases.iter().find(|c| c.case.name == first.case).map(|c| (c.case.base.clone(), c.case.head.clone()));
    let cases: Vec<Case> = set
        .cases
        .iter()
        .map(|c| {
            if base_head.as_ref().is_some_and(|(b, h)| *b == c.base && *h == c.head) {
                let mut c = c.clone();
                c.labels.get_or_insert_with(Vec::new).push(new_label.clone());
                c
            } else {
                c.clone()
            }
        })
        .collect();
    let out = rewrite(&set.cases_text, &cases);
    if let Err(error) = write_cases(place, &out.text) {
        return refused(
            "not_written",
            &format!("{} could not be written {}. No label was saved.", place.eval_dir.join(CASES_FILE).display(), error.because()),
        );
    }
    let mut updated = run.clone();
    for case_run in updated.cases.iter_mut().filter(|c| c.case.name == first.case) {
        for review in case_run.reviews.iter_mut() {
            if let Review::Done { rep, findings, .. } = review {
                for (at, judged) in findings.iter_mut().enumerate() {
                    if ids.contains(&comment_id(&run.run, &first.case, *rep, at)) {
                        judged.judgement.label = Some(answer.to_string());
                    }
                }
            }
        }
    }
    updated.scores = scores(&updated.cases, updated.reps);
    let saved = super::store::save(&place.eval_dir, &updated);
    let mut lines = vec![format!("Saved 1 label on {}, for {} {}.", first.case, picked.len(), words(picked.len(), "comment"))];
    if !out.kept_layout {
        lines.push(REWRITTEN.into());
    }
    if let Err(errors) = &saved {
        lines.push(format!(
            "{}. The label is in {CASES_FILE} and counts from the next run on, so don't label these comments again.",
            errors.join("\n")
        ));
    }
    lines.push(String::new());
    let text = lines.join("\n");
    if saved.is_ok() { Outcome::Done(text) } else { Outcome::Partly { code: "result_not_saved", stdout: text } }
}

const ZIP_MODE: u32 = 0o644;

pub(crate) fn export(place: &Place) -> Outcome {
    let set = match load_set(place) {
        Ok(set) => set,
        Err(outcome) => return outcome,
    };
    let repo_name = place.repo_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let target = place.eval_dir.join(format!("{repo_name}-evals.zip"));
    let zipped = (|| -> zip::result::ZipResult<Vec<u8>> {
        use std::io::Write;
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).unix_permissions(ZIP_MODE);
        writer.start_file(CONFIG_FILE, options)?;
        writer.write_all(set.config_text.as_bytes())?;
        writer.start_file(CASES_FILE, options)?;
        writer.write_all(set.cases_text.as_bytes())?;
        Ok(writer.finish()?.into_inner())
    })();
    let written = match zipped {
        Ok(bytes) => super::store::write_atomic(&target, &bytes, None),
        Err(error) => Err(FsError::plain(error.to_string())),
    };
    match written {
        Ok(()) => Outcome::Done(format!("Wrote {}\n", target.display())),
        Err(error) => refused("not_written", &format!("{} could not be written {}", target.display(), error.because())),
    }
}
