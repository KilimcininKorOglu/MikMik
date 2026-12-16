use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use crate::platform::{MetadataExt, Stat};

const ORGANIZATION_ENTRYPOINTS: [&str; 2] = ["remote_cowork", "remote_cowork_trigger"];
const MAX_LINKS: usize = 40;

fn reads_as_organization() -> bool {
    let entrypoint = crate::config::launch_env("CLAUDE_CODE_ENTRYPOINT").map(|value| value.trim().to_string());
    entrypoint.is_some_and(|entrypoint| ORGANIZATION_ENTRYPOINTS.contains(&entrypoint.as_str()))
        && !(crate::config::has_growthbook_payload()
            && crate::config::growthbook_feature("tengu_steady_bittern") == Some(serde_json::Value::Bool(false)))
}

pub(crate) fn holds(path: &Path) -> bool {
    static JUDGED: LazyLock<Mutex<HashMap<PathBuf, bool>>> = LazyLock::new(Default::default);
    if !reads_as_organization() {
        return false;
    }
    let path = PathBuf::from(super::posix_normalize(&path.to_string_lossy()));
    *JUDGED.lock().unwrap_or_else(|error| error.into_inner()).entry(path.clone()).or_insert_with(|| tamperable(&path))
}

pub(crate) fn could_write(path: &Path) -> bool {
    tamperable(&PathBuf::from(super::posix_normalize(&path.to_string_lossy())))
}

#[derive(Clone, Copy)]
struct Owner {
    uid: u32,
    gid: u32,
    mode: u32,
}

impl Owner {
    fn of(metadata: &Stat) -> Owner {
        Owner { uid: metadata.uid(), gid: metadata.gid(), mode: metadata.mode() }
    }
}

struct Actor {
    uids: Vec<u32>,
    groups: Vec<u32>,
}

impl Actor {
    fn current(euid: u32, uid: Option<u32>) -> Actor {
        let mut groups = crate::platform::getgroups();
        groups.extend(crate::platform::getegid());
        groups.extend(crate::platform::getgid());
        Actor { uids: match uid { Some(uid) if uid != euid => vec![euid, uid], _ => vec![euid] }, groups }
    }

    fn may_write(&self, file: Option<Owner>, folder: Option<Owner>) -> Option<bool> {
        for &uid in &self.uids {
            let answer = if uid == 0 {
                Some(true)
            } else {
                let present: Vec<Owner> = [file, folder].into_iter().flatten().collect();
                let writes = |owner: &Owner| {
                    owner.uid == uid || owner.mode & 0o002 != 0 || (owner.mode & 0o020 != 0 && self.groups.contains(&owner.gid))
                };
                if present.iter().any(writes) {
                    Some(true)
                } else if present.len() < 2 {
                    None
                } else {
                    Some(false)
                }
            };
            if answer != Some(false) {
                return answer;
            }
        }
        Some(false)
    }
}

fn refused_write(path: &Path) -> bool {
    crate::platform::access_w(path).is_err_and(|error| matches!(crate::platform::errno(&error), Some(libc::EACCES | libc::EPERM | libc::EROFS)))
}

fn tamperable(path: &Path) -> bool {
    let (euid, uid) = (crate::platform::geteuid(), crate::platform::getuid());
    if euid == Some(0) || uid == Some(0) {
        return true;
    }
    let Some(euid) = euid else { return false };
    let actor = Actor::current(euid, uid);
    let record = crate::platform::stat(path).ok().map(|metadata| Owner::of(&metadata));
    if actor.may_write(record, record) != Some(false) {
        return true;
    }
    if !refused_write(path) {
        return true;
    }
    walk(path, &actor)
}

fn walk(path: &Path, actor: &Actor) -> bool {
    walk_folders(path, actor).unwrap_or(true)
}

fn walk_folders(path: &Path, actor: &Actor) -> std::io::Result<bool> {
    let mut certain: HashMap<PathBuf, bool> = HashMap::new();
    let mut target = PathBuf::from(super::posix_normalize(&path.to_string_lossy()));
    for _ in 0..=MAX_LINKS {
        let parts: Vec<String> = target.to_string_lossy().split('/').filter(|part| !part.is_empty()).map(str::to_string).collect();
        let mut folder = PathBuf::from("/");
        let mut record: Option<Stat> = None;
        let mut next = None;
        for (index, part) in parts.iter().enumerate() {
            let safe = match certain.get(&folder).copied() {
                Some(safe) => safe,
                None => {
                    let metadata = match record.take() {
                        Some(metadata) => metadata,
                        None => crate::platform::lstat(&folder)?,
                    };
                    let owner = Owner::of(&metadata);
                    let safe = actor.may_write(Some(owner), Some(owner)) == Some(false) && refused_write(&folder);
                    certain.insert(folder.clone(), safe);
                    safe
                }
            };
            if !safe {
                return Ok(true);
            }
            let child = folder.join(part);
            if certain.contains_key(&child) {
                folder = child;
                record = None;
                continue;
            }
            let metadata = crate::platform::lstat(&child)?;
            if metadata.file_type().is_symlink() {
                let link = std::fs::read_link(&child)?;
                let link = link.to_string_lossy().into_owned();
                let steps: Vec<&str> = link.split('/').filter(|step| !step.is_empty() && *step != ".").collect();
                let last_up = steps.iter().rposition(|step| *step == "..").map_or(-1, |at| at as i64);
                let first_down = steps.iter().position(|step| *step != "..").map_or(-1, |at| at as i64);
                if last_up > first_down {
                    return Ok(true);
                }
                let base = if link.starts_with('/') { link.clone() } else { format!("{}/{link}", folder.to_string_lossy()) };
                let joined = std::iter::once(base).chain(parts[index + 1..].iter().cloned()).collect::<Vec<_>>().join("/");
                let resolved = super::posix_normalize(&joined);
                let resolved = if resolved.len() > 1 { resolved.trim_end_matches('/').to_string() } else { resolved };
                next = Some(PathBuf::from(resolved));
                break;
            }
            folder = child;
            record = Some(metadata);
        }
        match next {
            None => return Ok(false),
            Some(next) => target = next,
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{Actor, Owner};

    #[test]
    fn who_may_write() {
        let actor = Actor { uids: vec![501], groups: vec![20] };
        let owned = Owner { uid: 501, gid: 0, mode: 0o100600 };
        let root = Owner { uid: 0, gid: 0, mode: 0o100644 };
        let group = Owner { uid: 0, gid: 20, mode: 0o100664 };
        let other = Owner { uid: 0, gid: 0, mode: 0o100646 };
        assert_eq!(actor.may_write(Some(owned), Some(owned)), Some(true));
        assert_eq!(actor.may_write(Some(root), Some(root)), Some(false));
        assert_eq!(actor.may_write(Some(group), Some(group)), Some(true));
        assert_eq!(actor.may_write(Some(other), Some(other)), Some(true));
        assert_eq!(actor.may_write(None, None), None);
        assert_eq!(Actor { uids: vec![501, 0], groups: vec![] }.may_write(Some(root), Some(root)), Some(true));
    }
}
