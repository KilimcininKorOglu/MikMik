use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::format::words;
use super::git::{git_args, git_ok, literal, GitOpts};
use super::place::{read_plain, MAX_MIB};
use super::schema::RuleFile;
use super::Fault;

fn mentions(text: &str) -> Vec<String> {
    static LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\t\x0C\r ]*@([^\t\x0C\r @][^\t\x0C\r ]*)[\t\x0C\r ]*$").expect("mention"));
    static TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)[#?].*$").expect("tail"));
    let mut out: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let Some(found) = LINE.captures(line).and_then(|c| c.get(1)) else { continue };
        let name = TAIL.replace(found.as_str(), "").into_owned();
        if name.is_empty() {
            continue;
        }
        let normal = posix_normalize(name.trim_start_matches('/'));
        let normal = normal.strip_suffix('/').unwrap_or(&normal).to_string();
        if !out.contains(&normal) {
            out.push(normal);
        }
    }
    out
}

fn posix_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let mut out = parts.join("/");
    if out.is_empty() && !absolute {
        out = ".".into();
    }
    if trailing && !out.is_empty() {
        out.push('/');
    }
    if absolute { format!("/{out}") } else { out }
}

pub(crate) fn named_files(text: &str) -> Vec<String> {
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\w.-]+$").expect("plain"));
    mentions(text).into_iter().filter(|name| PLAIN.is_match(name) && !name.contains("..") && name != ".").collect()
}

fn read_rule(dir: &Path, name: &str) -> Result<RuleFile, Fault> {
    read_plain(&dir.join(name), MAX_MIB)
        .map(|text| RuleFile { path: name.to_string(), text })
        .map_err(|error| Fault::new(format!("{name} could not be read {}.", error.because()), "a rule file could not be read for a code review eval"))
}

#[derive(PartialEq)]
enum Kind {
    Dir,
    Link,
    File,
    Other,
}

fn kind_of(entry: &std::fs::DirEntry) -> Kind {
    match entry.file_type() {
        Ok(t) if t.is_dir() => Kind::Dir,
        Ok(t) if t.is_symlink() => Kind::Link,
        Ok(t) if t.is_file() => Kind::File,
        _ => Kind::Other,
    }
}

pub(crate) fn review_md_files(repo: &Path) -> Result<Vec<RuleFile>, Fault> {
    let entries: Vec<std::fs::DirEntry> = std::fs::read_dir(repo)
        .map_err(|error| Fault::plain(crate::plugin_eval::io_message(&error, "scandir", repo)))?
        .flatten()
        .collect();
    let kinds: Vec<(String, Kind)> = entries.iter().map(|e| (e.file_name().to_string_lossy().into_owned(), kind_of(e))).collect();
    let files: Vec<&String> = kinds.iter().filter(|(_, k)| *k == Kind::File).map(|(n, _)| n).collect();
    let mut candidates: Vec<&String> = kinds.iter().filter(|(n, k)| *k != Kind::Dir && n.to_lowercase() == "review.md").map(|(n, _)| n).collect();
    candidates.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let chosen = if candidates.iter().any(|n| n.as_str() == "REVIEW.md") { Some("REVIEW.md".to_string()) } else { candidates.first().map(|n| (*n).clone()) };
    let Some(chosen) = chosen else { return Ok(Vec::new()) };
    if !files.iter().any(|n| **n == chosen) {
        return Err(Fault::new(
            format!("{chosen} isn't a plain file (reviewers don't follow links). Replace it with one."),
            "REVIEW.md is not a plain file",
        ));
    }
    let top = read_rule(repo, &chosen)?;
    let named: Vec<String> = named_files(&top.text).into_iter().filter(|n| *n != chosen && files.iter().any(|f| *f == n)).collect();
    if named.is_empty() {
        return Ok(vec![top]);
    }
    let mut args: Vec<String> = ["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--"].iter().map(|a| a.to_string()).collect();
    args.extend(named.iter().map(|n| literal(n)));
    let listed = git_ok(repo, &args, &GitOpts::default())?;
    let listed: Vec<&str> = listed.split('\0').collect();
    let mut out = vec![top];
    for name in named.iter().filter(|n| listed.contains(&n.as_str())) {
        out.push(read_rule(repo, name)?);
    }
    Ok(out)
}

pub(crate) fn folder_review_md_note(repo: &Path) -> Vec<String> {
    let out = git_args(repo, &["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", ":(icase,glob)*/**/REVIEW.md"], &GitOpts::default());
    let n = super::format::count(&out.stdout, "\0");
    if n > 0 {
        vec![format!("Not under test: {n} REVIEW.md {} in folders. Reviews in a run don't follow them.", words(n, "file"))]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_files_keep_top_folder_names() {
        let text = "Rules\n@STYLE.md\n  @/docs/x.md\n@a/../b.md#frag\n@../out.md\n@notes.md?x\n";
        assert_eq!(named_files(text), vec!["STYLE.md", "b.md", "notes.md"]);
    }
}
