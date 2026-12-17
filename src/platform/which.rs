use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub(crate) fn which(name: &str) -> Option<PathBuf> {
    let path = crate::runtime_env::var_os("PATH");
    let pathext = crate::runtime_env::var_os("PATHEXT");
    which_in(name, path.as_deref(), pathext.as_deref())
}

pub(crate) fn which_on(name: &str, path: &str) -> Option<PathBuf> {
    let pathext = crate::runtime_env::var_os("PATHEXT");
    which_in(name, Some(OsStr::new(path)), pathext.as_deref())
}

pub(crate) fn which_in(name: &str, path: Option<&OsStr>, pathext: Option<&OsStr>) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let extensions = extensions(pathext);
    if name.contains('/') || (cfg!(windows) && name.contains('\\')) {
        return candidates(Path::new(name), name, &extensions).find(|candidate| is_executable(candidate));
    }
    std::env::split_paths(path?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| candidates(&dir.join(name), name, &extensions).find(|candidate| is_executable(candidate)))
}

fn candidates<'a>(base: &'a Path, name: &str, extensions: &'a [String]) -> impl Iterator<Item = PathBuf> + 'a {
    let lower = name.to_ascii_lowercase();
    let already = !cfg!(windows) || extensions.iter().any(|ext| lower.ends_with(ext.as_str()));
    let suffixed = (!already).then(|| {
        extensions.iter().map(move |ext| {
            let mut file = base.as_os_str().to_os_string();
            file.push(ext);
            PathBuf::from(file)
        })
    });
    already.then(|| base.to_path_buf()).into_iter().chain(suffixed.into_iter().flatten())
}

fn extensions(pathext: Option<&OsStr>) -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let listed: Vec<String> = pathext
        .map(|value| value.to_string_lossy().split(';').map(|ext| ext.trim().to_ascii_lowercase()).filter(|ext| ext.starts_with('.') && ext.len() > 1).collect())
        .unwrap_or_default();
    if listed.is_empty() { [".exe", ".cmd", ".bat"].map(String::from).to_vec() } else { listed }
}

pub(crate) fn is_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && (cfg!(not(unix)) || super::mode(&meta) & 0o111 != 0),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cr-which-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn finds_the_first_executable_on_path() {
        let first = scratch("first");
        let second = scratch("second");
        let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
        std::fs::write(second.join(name), "").unwrap();
        super::super::set_mode(&second.join(name), 0o755).unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        let found = which_in("tool", Some(&path), Some(OsStr::new(".EXE;.CMD"))).unwrap();
        assert_eq!(found, second.join(name));
        assert_eq!(which_in("missing", Some(&path), None), None);
        let _ = std::fs::remove_dir_all(first);
        let _ = std::fs::remove_dir_all(second);
    }

    #[cfg(unix)]
    #[test]
    fn skips_a_file_without_an_execute_bit() {
        let dir = scratch("plain");
        std::fs::write(dir.join("plain"), "").unwrap();
        assert_eq!(which_in("plain", Some(dir.as_os_str()), None), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
