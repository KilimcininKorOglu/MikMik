use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead as _, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::admin;
use super::git::{self, GitOut, Layout};
use super::layout::{self, Checked};
use super::Failure;

pub(super) const STASH_LABEL: &str = "refs/seed/stash";
pub(super) const ROOT_LABEL: &str = "refs/seed/root";
const SQUASH_FACTOR: u64 = 100;
const OBJECT_CAP: u64 = 5_000_000;
const DISK_USAGE_LIMIT: std::time::Duration = std::time::Duration::from_millis(5000);
const IDENTITY: [(&str, &str); 4] = [("GIT_AUTHOR_NAME", "git stash"), ("GIT_AUTHOR_EMAIL", "git@stash"), ("GIT_COMMITTER_NAME", "git stash"), ("GIT_COMMITTER_EMAIL", "git@stash")];
pub(super) const PARTIAL_CLONE: &str = "This partial clone does not hold every file of its working tree locally (a sparse checkout, or blobs never downloaded), so it cannot be uploaded without fetching from its remote, which the upload does not do \u{2014} a full clone, made without --filter, would upload. If no file is missing from the working tree, the index names an object that this repository has lost: `git fsck --name-objects` prints it as \u{201C}missing blob <id> (:<path>)\u{201D}, and `git rm --cached <path>` then `git add <path>` puts it back.";

fn debug(message: &str) {
    crate::skills::debug_log_line(message);
}

fn is_object_id(text: &str) -> bool {
    let hex = |text: &str| text.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
    (text.len() == 40 || text.len() == 64) && hex(text)
}

fn size_text(bytes: u64) -> String {
    crate::tools::persist::format_size(bytes as usize)
}

pub(super) struct Stop {
    error: String,
    reason: &'static str,
    labelled: bool,
}

impl Stop {
    fn git(error: String) -> Stop {
        Stop { error, reason: "git_error", labelled: false }
    }

    fn changed() -> Stop {
        Stop { error: admin::GIT_DIR_CHANGED.into(), reason: "git_dir_tampered", labelled: false }
    }
}

pub(super) fn seed_ref_failure(stderr: &str, admin_dir: Option<&Path>) -> Failure {
    Failure::Git(seed_ref_failed(stderr, admin_dir).error)
}

fn failed_git(what: &str, out: &GitOut) -> Stop {
    let said = layout::shown_stderr(&out.stderr);
    let fsck = if out.stderr == "git's own message is not shown, because it can quote private files" { "; `git fsck` in this checkout may show why" } else { "" };
    Stop::git(format!("{what} failed ({}){}{fsck}", out.code, if said.is_empty() { String::new() } else { format!(": {said}") }))
}

fn prepare_failed(error: &str) -> Stop {
    Stop::git(format!("Could not prepare the upload of this working tree ({error}). Retry; if it keeps failing, check that the temporary directory has room for a second copy of the bundle and that nothing else is writing to this checkout."))
}

fn seed_ref_failed(stderr: &str, admin_dir: Option<&Path>) -> Stop {
    debug(&format!("[gitBundle] could not update a temporary seed ref: {}", stderr.chars().take(200).collect::<String>()));
    let said = layout::clip(&layout::tn(layout::first_line(stderr.trim())), 300);
    let error = match admin_dir {
        Some(admin) => format!("Could not write a temporary ref in the private git directory that this upload builds in ({said}). Retry; if it keeps failing, check that {} is writable and its disk has room.", layout::th(&layout::parent(admin).to_string_lossy())),
        None => format!("Could not write the temporary ref this upload uses under .git/refs/seed ({said}). If another git process is running here, let it finish, then retry; if it keeps failing, check that this checkout\u{2019}s git directory is writable and its disk has room. If it fails even so, something that git did not put there may be in the way at .git/refs/seed. {}", layout::fresh_clone_advice()),
    };
    Stop { error, reason: "git_error", labelled: true }
}

fn relabel(from: &Path, to: &Path, labels: &[(&str, &str)]) -> Result<u64, String> {
    let written = (|| -> Result<u64, String> {
        let source = fs::File::open(from).map_err(|err| layout::node_error(&err, "open", from))?;
        let mut source = io::BufReader::new(source);
        let mut dest = fs::OpenOptions::new().write(true).create_new(true).open(to).map_err(|err| layout::node_error(&err, "open", to))?;
        let mut out: u64 = 0;
        let mut put = |dest: &mut fs::File, bytes: &[u8]| -> Result<(), String> {
            out += bytes.len() as u64;
            dest.write_all(bytes).map_err(|err| err.to_string())
        };
        let mut version = 0;
        let mut saw_ref = false;
        let mut applied: Vec<&str> = Vec::new();
        loop {
            let mut line = Vec::new();
            let read = source.read_until(b'\n', &mut line).map_err(|err| err.to_string())?;
            if read == 0 || line.last() != Some(&b'\n') {
                if line.len() > 65536 {
                    return Err("bundle header line too long".into());
                }
                return Err("bundle ended before the end of its header".into());
            }
            line.pop();
            if line.len() > 65536 {
                return Err("bundle header line too long".into());
            }
            let text: String = line.iter().map(|byte| *byte as char).collect();
            if version == 0 {
                version = match text.as_str() {
                    "# v2 git bundle" => 2,
                    "# v3 git bundle" => 3,
                    _ => return Err("not a v2 or v3 git bundle".into()),
                };
                put(&mut dest, format!("{text}\n").as_bytes())?;
                continue;
            }
            if text.is_empty() {
                if applied.len() != labels.len() {
                    return Err("bundle header does not name every ref to relabel".into());
                }
                put(&mut dest, b"\n")?;
                let mut rest = Vec::new();
                source.read_to_end(&mut rest).map_err(|err| err.to_string())?;
                put(&mut dest, &rest)?;
                return Ok(out);
            }
            let rewritten = if text.starts_with('@') {
                if version != 3 || saw_ref {
                    return Err("bundle capability line out of place".into());
                }
                text
            } else {
                saw_ref = true;
                let head = text.split(' ').next().unwrap_or("");
                if let Some(id) = head.strip_prefix('-') {
                    if !is_object_id(id) {
                        return Err("malformed bundle prerequisite line".into());
                    }
                    text
                } else {
                    let Some((id, name)) = text.split_once(' ').filter(|(id, name)| !name.is_empty() && is_object_id(id)) else {
                        return Err("malformed bundle ref line".into());
                    };
                    match labels.iter().find(|(from, _)| *from == name) {
                        Some((from, to)) => {
                            if applied.contains(from) {
                                return Err("bundle header names a ref to relabel twice".into());
                            }
                            applied.push(from);
                            format!("{id} {to}")
                        }
                        None if name.starts_with("refs/seed/") => return Err("bundle header carries a seed ref that is not this build's".into()),
                        None => text,
                    }
                }
            };
            let bytes: Vec<u8> = rewritten.chars().map(|c| c as u32 as u8).collect();
            put(&mut dest, &bytes)?;
            put(&mut dest, b"\n")?;
        }
    })();
    if let Err(error) = &written {
        if !error.contains("EEXIST") {
            let _ = fs::remove_file(to);
        }
    }
    written
}

fn relabelled(root: &Path, layout: &Layout, from: &Path, to: &Path, labels: &[(&str, &str)]) -> Result<u64, Stop> {
    let size = relabel(from, to, labels).map_err(|error| prepare_failed(&error))?;
    let listed = git::hardened(root, Some(layout), &["bundle", "list-heads", &to.to_string_lossy()], &[], None);
    if listed.code != 0 {
        return Err(prepare_failed(&format!("git bundle list-heads exited {}: {}", listed.code, layout::shown_stderr(&listed.stderr))));
    }
    Ok(size)
}

struct Heads {
    missing: Vec<String>,
    foreign: Vec<String>,
    not_held: Vec<String>,
    unlisted: Option<String>,
}

fn list_heads(root: &Path, layout: &Layout, bundle: &Path, asked: &[&str], expected: &[(&str, &str)], shown: &HashMap<String, String>) -> Heads {
    let asked: Vec<&str> = asked.iter().copied().filter(|name| !name.starts_with('-')).collect();
    let listed = git::hardened(root, Some(layout), &["bundle", "list-heads", &bundle.to_string_lossy()], &[], None);
    if listed.code != 0 {
        let said = layout::first_line(listed.stderr.trim()).to_string();
        return Heads { missing: asked.iter().map(|name| name.to_string()).collect(), foreign: Vec::new(), not_held: Vec::new(), unlisted: Some(if said.is_empty() { format!("exit {}", listed.code) } else { said }) };
    }
    let mut carried: Vec<(String, String)> = Vec::new();
    for line in listed.text().split('\n') {
        let mut parts = line.split(' ');
        if let (Some(id), Some(name)) = (parts.next(), parts.next()) {
            match carried.iter_mut().find(|(known, _)| known == name) {
                Some(entry) => entry.1 = id.to_string(),
                None => carried.push((name.to_string(), id.to_string())),
            }
        }
    }
    let carried_id = |name: &str| carried.iter().find(|(known, _)| known == name).map(|(_, id)| id.as_str());
    let missing: Vec<String> = asked
        .iter()
        .filter(|name| match (carried_id(name), expected.iter().find(|(known, _)| known == *name)) {
            (None, _) => true,
            (Some(id), Some((_, want))) => id != *want,
            _ => false,
        })
        .map(|name| name.to_string())
        .collect();
    let foreign: Vec<String> = carried
        .iter()
        .filter(|(name, id)| !expected.iter().any(|(known, _)| known == name) && shown.get(name) != Some(id))
        .map(|(name, _)| name.clone())
        .collect();
    if !missing.is_empty() || !foreign.is_empty() {
        return Heads { missing, foreign, not_held: Vec::new(), unlisted: None };
    }
    let ids: String = carried.iter().map(|(_, id)| format!("{id}\n")).collect();
    let checked = git::hardened(root, Some(layout), &["cat-file", "--batch-check"], &[], Some(ids.as_bytes()));
    let not_held = if checked.code == 0 {
        let text = checked.text();
        carried.iter().filter(|(_, id)| text.contains(&format!("{id} missing"))).map(|(name, _)| name.clone()).collect()
    } else {
        carried.iter().map(|(name, _)| name.clone()).collect()
    };
    Heads { missing, foreign, not_held, unlisted: None }
}

fn heads_failure(heads: Heads) -> Option<Stop> {
    if let Some(said) = heads.unlisted {
        return Some(Stop::git(format!("git bundle list-heads failed: {}", layout::shown_stderr(&said))));
    }
    if !heads.missing.is_empty() {
        return Some(Stop::git(format!(
            "git bundle create left out or altered {}: another ref in this repository (a branch or tag spelled like it) makes the name ambiguous, or the temporary ref was rewritten while the bundle was made, so the upload would not carry your changes as captured. Make sure nothing else is writing to this checkout, rename or delete such a branch or tag (see `git for-each-ref`), then retry.",
            layout::names(&heads.missing, 10)
        )));
    }
    if !heads.foreign.is_empty() {
        return Some(Stop {
            error: format!(
                "git bundle create packed {}, which this checkout did not show when the upload read its refs: its refs changed, or were redirected elsewhere, while the bundle was made. Make sure nothing else is writing to this checkout, inspect its git directory (a commondir file there was not written by git), then retry.",
                layout::names(&heads.foreign, 10)
            ),
            reason: "git_dir_tampered",
            labelled: true,
        });
    }
    (!heads.not_held.is_empty()).then(|| Stop {
        error: format!(
            "git bundle create packed {} at commits this checkout's own object store does not hold: another object store stood in while the bundle was made. Make sure nothing else is writing to this checkout's git directory (objects/info in particular), then retry.",
            layout::names(&heads.not_held, 10)
        ),
        reason: "git_dir_tampered",
        labelled: true,
    })
}

pub(super) struct Bundling<'a> {
    pub root: &'a Path,
    pub checked: &'a Checked,
    pub path: PathBuf,
    pub max_bytes: u64,
    pub seed_stash: &'a str,
    pub seed_root: &'a str,
    pub stash_commit: Option<&'a str>,
    pub head_resolves: bool,
    pub force_squashed: bool,
    pub skip_all_refs: bool,
    pub partial_clone: bool,
}

pub(super) struct Built {
    pub path: PathBuf,
    pub size: u64,
    pub scope: &'static str,
}

impl Bundling<'_> {
    fn layout(&self) -> &Layout {
        &self.checked.layout
    }

    fn run(&self, args: &[&str], env: &[(&str, String)]) -> GitOut {
        git::hardened(self.root, Some(self.layout()), args, env, None)
    }

    fn seed_refs(&self) -> [&str; 2] {
        [self.seed_stash, self.seed_root]
    }

    fn unchanged(&self) -> bool {
        admin::mid_build(self.checked, &self.seed_refs()).is_none()
    }

    fn relabelled_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.relabelled", self.path.display()))
    }

    fn shown(&self) -> Option<HashMap<String, String>> {
        if !self.unchanged() {
            return None;
        }
        let refs = self.run(&["for-each-ref", "--format=%(objectname) %(refname)", "refs/heads/", "refs/tags/"], &[]);
        let head = self.run(&["rev-parse", "-q", "--verify", "HEAD"], &[]);
        if refs.code != 0 || (head.code != 0 && head.exit_code != Some(1)) || !self.unchanged() {
            return None;
        }
        let mut shown: HashMap<String, String> = refs.text().split('\n').filter_map(|line| line.split_once(' ').map(|(id, name)| (name.to_string(), id.to_string()))).collect();
        if head.code == 0 {
            shown.insert("HEAD".into(), head.text().trim().to_string());
        }
        Some(shown)
    }

    fn packed_size(&self) -> (Option<u64>, Option<u64>) {
        let objects: Vec<(&str, String)> = self.layout().borrowed_objects.iter().map(|dir| ("GIT_OBJECT_DIRECTORY", dir.to_string_lossy().into_owned())).collect();
        let counted = self.run(&["count-objects", "-v"], &objects);
        if counted.code != 0 {
            return (None, None);
        }
        let text = counted.text();
        let field = |name: &str| text.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.trim().parse::<u64>().ok()));
        let (size, in_pack) = (field("size-pack:").map(|kib| kib * 1024), field("in-pack:"));
        let Some(packed) = size else { return (size, in_pack) };
        if self.force_squashed || packed <= self.max_bytes || packed > SQUASH_FACTOR * self.max_bytes || in_pack.is_some_and(|count| count > OBJECT_CAP) {
            return (size, in_pack);
        }
        let config = self.run(&["config", "-z", "--list"], &[]);
        if config.code != 0 || partial_clone_config(&config.text()) {
            return (size, in_pack);
        }
        let usage = git::hardened_within(self.root, Some(self.layout()), &["rev-list", "--disk-usage", "--objects", "--missing=allow-any", "--all"], &[], None, DISK_USAGE_LIMIT);
        let text = usage.text();
        let digits = text.trim_end();
        let reachable = (usage.code == 0 && !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())).then(|| digits.parse::<u64>().ok()).flatten();
        match reachable {
            Some(reachable) if reachable < packed => {
                debug(&format!("[gitBundle] packs hold {packed} bytes but only {reachable} are reachable: sizing the tiers by the reachable figure"));
                (Some(reachable), in_pack)
            }
            _ => (size, in_pack),
        }
    }

    fn tier(&self, scope: &'static str, refs: &[&str]) -> Result<Option<Built>, Stop> {
        let Some(shown) = self.shown() else { return Err(Stop::changed()) };
        let path = self.path.to_string_lossy().into_owned();
        let mut args = vec!["bundle", "create", path.as_str()];
        args.extend_from_slice(refs);
        if self.stash_commit.is_some() {
            args.push(self.seed_stash);
        }
        args.push("--");
        let created = self.run(&args, &[]);
        if !self.unchanged() {
            return Err(Stop::changed());
        }
        if created.code != 0 {
            return Err(failed_git(&format!("git bundle create {}", layout::shown_stderr(&refs.join(" "))), &created));
        }
        let size = fs::metadata(&self.path).map(|meta| meta.len()).unwrap_or(0);
        if size > self.max_bytes {
            debug(&format!("[gitBundle] {scope} bundle is {:.1}MB (> {:.0}MB cap), trying the next tier", size as f64 / 1024.0 / 1024.0, self.max_bytes as f64 / 1024.0 / 1024.0));
            return Ok(None);
        }
        let (bundle, size) = match self.stash_commit {
            Some(_) => {
                let to = self.relabelled_path();
                let size = relabelled(self.root, self.layout(), &self.path, &to, &[(self.seed_stash, STASH_LABEL)])?;
                (to, size)
            }
            None => (self.path.clone(), size),
        };
        let mut asked: Vec<&str> = refs.to_vec();
        let mut expected: Vec<(&str, &str)> = Vec::new();
        if let Some(stash) = self.stash_commit {
            asked.push(STASH_LABEL);
            expected.push((STASH_LABEL, stash));
        }
        let heads = list_heads(self.root, self.layout(), &bundle, &asked, &expected, &shown);
        if !self.unchanged() {
            return Err(Stop::changed());
        }
        match heads_failure(heads) {
            Some(stop) => Err(stop),
            None => Ok(Some(Built { path: bundle, size, scope })),
        }
    }

    fn head_tree(&self) -> Result<Option<String>, Stop> {
        if !self.unchanged() {
            return Err(Stop::changed());
        }
        let out = self.run(&["rev-parse", "-q", "--verify", "HEAD^{tree}"], &[]);
        if !self.unchanged() {
            return Err(Stop::changed());
        }
        let tree = out.text().trim().to_string();
        Ok((out.code == 0 && is_object_id(&tree)).then_some(tree))
    }

    fn build(&self) -> Result<Built, Stop> {
        let (packed, in_pack) = self.packed_size();
        let over = packed.is_some_and(|size| size > self.max_bytes);
        let skip_all = self.force_squashed || self.skip_all_refs || over;
        let way_over = packed.is_some_and(|size| size > 3 * self.max_bytes);
        let skip_head = self.force_squashed || way_over;
        let hopeless = way_over && (packed.is_some_and(|size| size > SQUASH_FACTOR * self.max_bytes) || in_pack.is_some_and(|count| count > OBJECT_CAP));
        if self.force_squashed {
            debug("[gitBundle] forceScope=squashed \u{2014} skipping the all-branches and HEAD tiers");
        } else if over {
            debug(&format!(
                "[gitBundle] size-pack {:.0}MB > {:.0}MB cap; skipping all-branches{}{}",
                packed.unwrap_or(0) as f64 / 1024.0 / 1024.0,
                self.max_bytes as f64 / 1024.0 / 1024.0,
                if skip_head { " and HEAD" } else { "" },
                if hopeless { " and squashed" } else { "" }
            ));
        }
        if !skip_all {
            let mut refs = vec!["--glob=refs/heads/*", "--glob=refs/tags/*"];
            if self.head_resolves {
                refs.push("HEAD");
            }
            if let Some(built) = self.tier("all", &refs)? {
                return Ok(built);
            }
        }
        if !skip_head {
            if let Some(built) = self.tier("head", &["HEAD"])? {
                return Ok(built);
            }
        }
        if hopeless {
            return Err(Stop {
                error: format!("This repository is too large to upload: its git history is {}, and an upload can be at most {}", packed.map_or_else(|| "?".into(), size_text), size_text(self.max_bytes)),
                reason: "too_large",
                labelled: false,
            });
        }
        let tree = match self.stash_commit {
            Some(stash) => format!("{stash}^{{tree}}"),
            None => match self.head_tree()? {
                Some(tree) => tree,
                None => return Err(Stop::git("git rev-parse HEAD^{tree} failed: HEAD names no commit".into())),
            },
        };
        let identity: Vec<(&str, String)> = IDENTITY.iter().map(|(name, value)| (*name, value.to_string())).collect();
        let commit = self.run(&["commit-tree", &tree, "-m", "seed"], &identity);
        if commit.code != 0 {
            return Err(failed_git("git commit-tree", &commit));
        }
        let commit = commit.text().trim().to_string();
        if !self.unchanged() {
            return Err(Stop::changed());
        }
        let held = self.run(&["update-ref", "--no-deref", self.seed_root, &commit], &[]);
        if held.code != 0 {
            return Err(seed_ref_failed(&held.stderr, self.layout().admin_dir.as_deref()));
        }
        let path = self.path.to_string_lossy().into_owned();
        let created = self.run(&["bundle", "create", &path, self.seed_root, "--"], &[]);
        if !self.unchanged() {
            return Err(Stop::changed());
        }
        if created.code != 0 {
            return Err(if self.partial_clone { Stop::git(PARTIAL_CLONE.into()) } else { failed_git("git bundle create for the squashed root", &created) });
        }
        let size = fs::metadata(&self.path).map(|meta| meta.len()).unwrap_or(0);
        if size > self.max_bytes {
            return Err(Stop {
                error: format!("This repository is too large to upload: even without its history it is {}, and an upload can be at most {}", size_text(size), size_text(self.max_bytes)),
                reason: "too_large",
                labelled: false,
            });
        }
        let to = self.relabelled_path();
        let size = relabelled(self.root, self.layout(), &self.path, &to, &[(self.seed_root, ROOT_LABEL)])?;
        let heads = list_heads(self.root, self.layout(), &to, &[ROOT_LABEL], &[(ROOT_LABEL, commit.as_str())], &HashMap::new());
        if !self.unchanged() {
            return Err(Stop::changed());
        }
        match heads_failure(heads) {
            Some(stop) => Err(stop),
            None => Ok(Built { path: to, size, scope: "squashed" }),
        }
    }
}

pub(super) fn bundle(bundling: &Bundling) -> Result<Built, Failure> {
    let stop = match bundling.build() {
        Ok(built) => return Ok(built),
        Err(stop) => stop,
    };
    debug(&format!("[gitBundle] {}", stop.error));
    let fault = (!stop.labelled && stop.reason == "git_dir_tampered").then(|| admin::mid_build(bundling.checked, &bundling.seed_refs())).flatten();
    let error = fault.map_or(stop.error, admin::fault_text);
    Err(match stop.reason {
        "git_error" => Failure::Git(error),
        "too_large" => Failure::TooLarge(error),
        _ => Failure::Refused(error),
    })
}

pub(super) fn partial_clone_config(listed: &str) -> bool {
    listed.split('\0').any(|entry| {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        key == "extensions.partialclone"
            || key.starts_with("remote.") && key.ends_with(".partialclonefilter")
            || key.starts_with("remote.") && key.ends_with(".promisor") && !["false", "no", "off", "0", ""].contains(&value.to_lowercase().as_str())
    })
}

pub(super) fn shallow(root: &Path, layout: &Layout) -> &'static str {
    let probe = git::hardened(root, Some(layout), &["rev-parse", "--is-shallow-repository", "--git-path", "shallow"], &[], None);
    let text = probe.text();
    let mut lines = text.split('\n').map(|line| line.trim_end_matches('\r'));
    if probe.code != 0 || lines.next() != Some("true") {
        return "not_shallow";
    }
    let file = lines.next().filter(|path| !path.is_empty()).map_or_else(|| root.join(".git").join("shallow"), |path| layout::under(root, path));
    let run = |args: &[&str]| git::hardened(root, Some(layout), args, &[], None);
    let unborn = run(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).exit_code == Some(1);
    let cut = if unborn { "unborn_cut" } else { "cut" };
    let Some(boundary) = shallow_list(&file) else { return cut };
    for commit in boundary {
        if unborn {
            let holds = run(&["for-each-ref", "--count=1", "--format=%(refname)", &format!("--contains={commit}"), "refs/heads/", "refs/tags/"]);
            if holds.exit_code == Some(0) && holds.text().trim().is_empty() {
                continue;
            }
        } else {
            let ancestor = run(&["merge-base", "--is-ancestor", &commit, "HEAD"]);
            if ancestor.exit_code == Some(1) {
                continue;
            }
            if ancestor.exit_code != Some(0) {
                return cut;
            }
        }
        let body = run(&["cat-file", "commit", &commit]);
        let text = body.text();
        let header = text.split("\n\n").next().unwrap_or("");
        if body.exit_code != Some(0) || header.split('\n').any(|line| line.starts_with("parent ")) {
            return cut;
        }
    }
    if unborn { "unborn" } else { "complete" }
}

pub(super) fn shallow_note(state: &str) -> &'static str {
    match state {
        "complete" => "HEAD's history is complete \u{2014} bundling it as usual, without the widest tier",
        "cut" => "HEAD's history crosses the boundary \u{2014} bundling a snapshot of the working tree, without history",
        "unborn" => "HEAD is unborn and no local branch or tag is cut \u{2014} trying the widest tier (branches and tags), the only one that can carry it",
        _ => "HEAD is unborn and a local branch or tag is cut \u{2014} nothing can be bundled",
    }
}

fn shallow_list(file: &Path) -> Option<Vec<String>> {
    if !fs::symlink_metadata(file).ok()?.is_file() {
        return None;
    }
    let mut source = fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK).open(file).ok()?;
    let meta = source.metadata().ok()?;
    if !meta.is_file() || meta.len() > 65 * 65 {
        return None;
    }
    let mut text = String::new();
    source.read_to_string(&mut text).ok()?;
    let lines: Vec<String> = text.split('\n').map(|line| line.trim_end_matches('\r').to_string()).filter(|line| !line.is_empty()).collect();
    let hex = regex::Regex::new(r"^[0-9a-f]{40,64}$").expect("static regex");
    (lines.len() <= 64 && lines.iter().all(|line| hex.is_match(line))).then_some(lines)
}

pub(super) fn read_back(path: &Path, max: u64) -> Result<Vec<u8>, Failure> {
    let failed = |detail: String| {
        debug(&format!("[gitBundle] bundle unreadable after create: {detail}"));
        Failure::Git(format!("The bundle could not be read back for upload ({}).", layout::clip(&layout::tn(&detail), 200)))
    };
    let mut source = fs::OpenOptions::new()
        .read(true)
        .custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK)
        .open(path)
        .map_err(|err| failed(format!("Error: {}", layout::node_error(&err, "open", path))))?;
    let meta = source.metadata().map_err(|err| failed(format!("Error: {err}")))?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(failed("not a single regular file".into()));
    }
    if meta.len() > max {
        return Err(failed(format!("bundle grew to {} bytes", meta.len())));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    source.read_to_end(&mut bytes).map_err(|err| failed(format!("Error: {err}")))?;
    if bytes.len() as u64 != meta.len() {
        return Err(failed("changed while being read".into()));
    }
    Ok(bytes)
}

struct Header {
    format: &'static str,
    ids: Vec<String>,
    pack_offset: usize,
}

fn header(bundle: &[u8]) -> Option<Header> {
    let end = bundle.windows(2).position(|pair| pair == b"\n\n")?;
    let text: String = bundle[..end].iter().map(|byte| *byte as char).collect();
    let lines: Vec<&str> = text.split('\n').collect();
    let first_ref = lines.iter().enumerate().position(|(index, line)| index > 0 && !line.starts_with('@'))?;
    let format = match lines[..first_ref].join("\n").as_str() {
        "# v2 git bundle" | "# v3 git bundle\n@object-format=sha1" => "sha1",
        "# v3 git bundle\n@object-format=sha256" => "sha256",
        _ => return None,
    };
    let width = if format == "sha1" { 40 } else { 64 };
    let mut ids = Vec::new();
    let mut names: Vec<&str> = Vec::new();
    for line in &lines[first_ref..] {
        let (id, name) = line.split_once(' ')?;
        let hex = id.len() == width && id.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
        if !hex || name.is_empty() || name.chars().any(|c| (c as u32) <= 0x20 || c as u32 == 0x7f) || names.contains(&name) {
            return None;
        }
        names.push(name);
        ids.push(id.to_string());
    }
    Some(Header { format, ids, pack_offset: end + 2 })
}

fn empty_tree(format: &str) -> &'static str {
    if format == "sha256" { "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321" } else { "4b825dc642cb6eb9a060e54bf8d69288fbee4904" }
}

fn index_lists(index: &Path, id: &str) -> Option<bool> {
    const MAGIC: &[u8] = b"\xfftOc\x00\x00\x00\x02";
    let bytes = fs::read(index).ok()?;
    let table = MAGIC.len() + 1024;
    if bytes.len() < table || &bytes[..MAGIC.len()] != MAGIC {
        return None;
    }
    let wanted: Vec<u8> = (0..id.len() / 2).map(|at| u8::from_str_radix(&id[2 * at..2 * at + 2], 16).unwrap_or(0)).collect();
    let fanout = |at: i32| -> usize {
        if at < 0 {
            return 0;
        }
        let start = MAGIC.len() + at as usize * 4;
        u32::from_be_bytes([bytes[start], bytes[start + 1], bytes[start + 2], bytes[start + 3]]) as usize
    };
    let (from, to) = (fanout(wanted[0] as i32 - 1), fanout(wanted[0] as i32));
    if table + to * wanted.len() > bytes.len() {
        return None;
    }
    Some((from..to).any(|at| bytes[table + at * wanted.len()..table + (at + 1) * wanted.len()] == wanted[..]))
}

fn scratch_env(dir: &Path) -> Vec<(&'static str, String)> {
    let at = |rest: &[&str]| rest.iter().fold(dir.to_path_buf(), |path, part| path.join(part)).to_string_lossy().into_owned();
    vec![
        ("GIT_DIR", at(&[])),
        ("GIT_COMMON_DIR", at(&[])),
        ("GIT_WORK_TREE", at(&[])),
        ("GIT_OBJECT_DIRECTORY", at(&["objects"])),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", String::new()),
        ("GIT_NO_LAZY_FETCH", "1".into()),
        ("GIT_GRAFT_FILE", at(&["info", "grafts"])),
        ("GIT_SHALLOW_FILE", at(&["shallow"])),
        ("GIT_NO_REPLACE_OBJECTS", "1".into()),
        ("GIT_CONFIG_NOSYSTEM", "1".into()),
        ("GIT_CONFIG_GLOBAL", at(&["no-global-config"])),
        ("GIT_CONFIG_COUNT", "0".into()),
        ("GIT_CONFIG_PARAMETERS", String::new()),
        ("GIT_ATTR_NOSYSTEM", "1".into()),
        ("XDG_CONFIG_HOME", at(&[])),
        ("GIT_TEST_PACK_PATH_WALK", "0".into()),
        ("LC_ALL", "C".into()),
        ("LANGUAGE", "C".into()),
    ]
}

fn make_scratch(dir: &Path, format: &str) -> Result<(), String> {
    fs::create_dir(dir).map_err(|err| format!("Error: {}", layout::node_error(&err, "mkdir", dir)))?;
    let made = (|| -> io::Result<()> {
        fs::create_dir_all(dir.join("objects").join("pack"))?;
        fs::create_dir(dir.join("refs"))?;
        fs::write(dir.join("HEAD"), "ref: refs/heads/rebuild\n")?;
        if format == "sha256" {
            fs::write(dir.join("config"), "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n")?;
        }
        Ok(())
    })();
    made.map_err(|err| {
        remove_scratch(dir);
        format!("Error: {err}")
    })
}

fn remove_scratch(dir: &Path) {
    let pack = dir.join("objects").join("pack");
    if let Ok(names) = fs::read_dir(&pack) {
        for name in names.flatten() {
            let _ = fs::set_permissions(name.path(), fs::Permissions::from_mode(0o644));
        }
    }
    let _ = fs::remove_dir_all(dir);
}

fn what_git_said(out: &GitOut) -> String {
    let said = layout::first_line(out.stderr.trim());
    if !said.is_empty() {
        said.to_string()
    } else if out.exit_code.is_none() {
        "git did not finish".into()
    } else {
        format!("exit {}", out.code)
    }
}

fn check(root: &Path, layout: &Layout, bundle: &[u8], scratch_root: &Path) -> Result<(), (&'static str, String)> {
    let Some(found) = header(bundle) else { return Err(("header", "not a whole bundle".into())) };
    let pack = &bundle[found.pack_offset..];
    let dir = scratch_root.join("check");
    make_scratch(&dir, found.format).map_err(|detail| ("scratch", detail))?;
    let checked = (|| {
        let env = scratch_env(&dir);
        let dir_text = dir.to_string_lossy().into_owned();
        let indexed = git::hardened(root, Some(layout), &["-C", &dir_text, "index-pack", "--index-version=2", "--stdin"], &env, Some(pack));
        if indexed.code != 0 {
            return Err((if indexed.exit_code.is_none() { "unfinished" } else { "index" }, what_git_said(&indexed)));
        }
        let text = indexed.text();
        let name = text.lines().find_map(|line| line.strip_prefix("pack\t")).filter(|hex| hex.chars().all(|c| c.is_ascii_hexdigit())).unwrap_or("");
        let base = dir.join("objects").join("pack").join(format!("pack-{name}"));
        let Ok(packed) = fs::metadata(base.with_extension("pack")) else { return Err(("index", "no indexed pack to read".into())) };
        if packed.len() != pack.len() as u64 {
            return Err(("trailing", format!("{} bytes follow the pack", pack.len() as i128 - packed.len() as i128)));
        }
        let empty = empty_tree(found.format);
        let Some(holds_empty) = index_lists(&base.with_extension("idx"), empty) else { return Err(("index", "no pack index to read".into())) };
        let mut wanted: Vec<String> = Vec::new();
        for id in &found.ids {
            if !wanted.contains(id) {
                wanted.push(id.clone());
            }
        }
        wanted.push(format!("^{empty}"));
        let input = format!("{}\n", wanted.join("\n"));
        let walked = git::hardened(root, Some(layout), &["-C", &dir_text, "rev-list", "--objects", "--count", "--stdin"], &env, Some(input.as_bytes()));
        let raw = layout::raw_stderr(&walked);
        let complained = raw.lines().any(|line| line.starts_with("error:") || line.starts_with("fatal:"));
        if walked.code != 0 || complained {
            let damaged = regex::Regex::new(r"unable to read [0-9a-f]{40}|missing (?:blob|tree|commit|tag) object|bad (?:tree )?object [0-9a-f]{40}|[Cc]ould not read [0-9a-f]{40}|Failed to traverse parents|bogus commit object|too-short tree (?:object|file)|malformed mode in tree entry|empty filename in tree entry|[Oo]bject [0-9a-f]{40,64} (?:is a \w+, )?not a (?:tree|commit|blob|tag)|mode, but is not a (?:tree|blob)|exceeded maximum allowed tree depth").expect("static regex");
            let kind = if walked.exit_code.is_none() { "unfinished" } else if damaged.is_match(raw) { "objects" } else { "walk" };
            return Err((kind, what_git_said(&walked)));
        }
        if pack.len() < 12 {
            return Err(("walk", "git printed no object count".into()));
        }
        let packed_count = u32::from_be_bytes([pack[8], pack[9], pack[10], pack[11]]) as i64 - i64::from(holds_empty);
        let counted = walked.text().trim().to_string();
        if counted.is_empty() || !counted.chars().all(|c| c.is_ascii_digit()) {
            return Err(("walk", "git printed no object count".into()));
        }
        if counted == packed_count.to_string() {
            Ok(())
        } else {
            Err(("unlisted", format!("{packed_count} objects packed, its refs lead to {counted}, the empty tree not counted")))
        }
    })();
    remove_scratch(&dir);
    checked
}

pub(super) fn checked_before_upload(root: &Path, layout: &Layout, bundle: &[u8], scratch_root: &Path) -> Result<(), Failure> {
    let Err((kind, detail)) = check(root, layout, bundle, scratch_root) else { return Ok(()) };
    debug(&format!("[gitBundle] the bundle failed its check ({kind}): {detail}"));
    let said = layout::clip(&layout::tn(&detail), 200);
    Err(match kind {
        "objects" => Failure::Refused(format!("Not uploading this working tree: git could not read a complete history back out of the bundle it just made ({said}), so an object in this repository's .git/objects is most likely damaged. Run `git fsck` in this checkout, repair or re-clone the repository, then retry.")),
        "unlisted" => Failure::Refused(format!("Not uploading this working tree: the bundle git just made carries objects that none of the branches and tags it lists lead to ({said}). In `git for-each-ref`, look for a name that holds refs/ twice (such as refs/tags/refs/heads/x), rename or delete that branch or tag (on the remote too, or the next fetch brings it back), then retry.")),
        "trailing" => Failure::Refused(format!("Not uploading this working tree: the bundle git just made does not end with its pack ({said}). git does not write that on its own, so a pack file in this repository's .git/objects is most likely damaged or was not written by git. Clone the repository anew, then retry.")),
        _ => Failure::Git(format!("Could not check the bundle before upload, so nothing was uploaded ({said}). Retry; if it happens again, run `git fsck` in this checkout.")),
    })
}
