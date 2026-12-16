use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

const MODE_MASK: u32 = 0o755;

pub(super) fn entries(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let entries = crate::cmd_import_conversations::unzip(data)?;
    for (name, _) in &entries {
        let relative = Path::new(name).components().all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
        let drive = name.len() >= 2 && name.as_bytes()[1] == b':';
        if !relative || drive || name.starts_with(['/', '\\']) || name.split(['/', '\\']).any(|part| part == "..") {
            let shown: String = name.chars().take(120).collect();
            return Err(format!("Unsafe file path detected: \"{shown}\". Path traversal or absolute paths are not allowed."));
        }
    }
    Ok(entries)
}

pub(super) fn modes(data: &[u8]) -> HashMap<String, u32> {
    let mut modes = HashMap::new();
    let u16_at = |at: usize| data.get(at..at + 2).map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]) as usize);
    let u32_at = |at: usize| data.get(at..at + 4).map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    if data.len() < 22 {
        return modes;
    }
    let lowest = data.len().saturating_sub(22 + 65_535);
    let Some(end) = (lowest..=data.len() - 22).rev().find(|at| u32_at(*at) == Some(0x0605_4b50)) else { return modes };
    let (Some(count), Some(offset)) = (u16_at(end + 10), u32_at(end + 16)) else { return modes };
    let mut at = offset as usize;
    for _ in 0..count {
        if at + 46 > data.len() || u32_at(at) != Some(0x0201_4b50) {
            break;
        }
        let (Some(made_by), Some(name_len), Some(extra_len), Some(comment_len), Some(external)) =
            (u16_at(at + 4), u16_at(at + 28), u16_at(at + 30), u16_at(at + 32), u32_at(at + 38))
        else {
            break;
        };
        let name = String::from_utf8_lossy(data.get(at + 46..at + 46 + name_len).unwrap_or_default()).into_owned();
        let mode = (external >> 16) & 0xffff;
        if made_by >> 8 == 3 && mode != 0 {
            modes.insert(name, mode);
        }
        at += 46 + name_len + extra_len + comment_len;
    }
    modes
}

fn is_text(name: &str) -> bool {
    [".json", ".js", ".ts", ".txt", ".md", ".yml", ".yaml"].iter().any(|ending| name.ends_with(ending))
}

fn through_link(root: &Path, target: &Path) -> Option<PathBuf> {
    let relative = target.strip_prefix(root).ok()?;
    let mut at = root.to_path_buf();
    let parts: Vec<_> = relative.components().collect();
    for part in &parts[..parts.len().saturating_sub(1)] {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => return Some(at),
            Ok(meta) if !meta.is_dir() => return Some(at),
            _ => {}
        }
    }
    None
}

pub(super) fn write_all(entries: &[(String, Vec<u8>)], dir: &Path, modes: &HashMap<String, u32>, progress: Option<&dyn Fn(&str)>) -> Result<usize, String> {
    if let Some(progress) = progress {
        progress("Extracting files...");
    }
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let mut files: Vec<&(String, Vec<u8>)> = entries.iter().filter(|(name, _)| !name.ends_with('/')).collect();
    files.sort_by_key(|(name, _)| name == "manifest.json");
    let total = files.len();
    let mut written = 0;
    for (name, bytes) in files {
        let target = dir.join(name);
        if let Some(link) = through_link(dir, &target) {
            return Err(format!("Refused to extract {name}: {} is a link or not a folder", link.display()));
        }
        let content = if is_text(name) { super::decode_text(bytes).into_bytes() } else { bytes.clone() };
        let current = std::fs::symlink_metadata(&target).ok();
        if !current.is_some_and(|meta| meta.is_file() && meta.len() == content.len() as u64) {
            match std::fs::symlink_metadata(&target) {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&target).map_err(|error| error.to_string())?,
                Ok(_) => std::fs::remove_file(&target).map_err(|error| error.to_string())?,
                Err(_) => {}
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
            std::io::Write::write_all(&mut options.open(&target).map_err(|error| error.to_string())?, &content).map_err(|error| error.to_string())?;
            written += 1;
            if written % 10 == 0 {
                if let Some(progress) = progress {
                    progress(&format!("Extracted {written}/{total} files"));
                }
            }
        }
        #[cfg(unix)]
        if let Some(mode) = modes.get(name.as_str()).filter(|mode| *mode & 0o111 != 0) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode & MODE_MASK));
        }
        #[cfg(not(unix))]
        let _ = (modes, MODE_MASK);
    }
    crate::skills::debug_log_line(&format!("Extracted {written} files to {}", dir.display()));
    if let Some(progress) = progress {
        progress(&format!("Extraction complete ({written} files)"));
    }
    Ok(written)
}

fn write_twice(entries: &[(String, Vec<u8>)], dir: &Path, modes: &HashMap<String, u32>, progress: Option<&dyn Fn(&str)>) -> Result<(), String> {
    if write_all(entries, dir, modes, progress)? > 0 {
        write_all(entries, dir, modes, progress)?;
    }
    Ok(())
}

pub(super) fn extract(entries: &[(String, Vec<u8>)], dir: &Path, modes: &HashMap<String, u32>, progress: Option<&dyn Fn(&str)>) -> Result<(), String> {
    if super::cache::present(dir) {
        return write_twice(entries, dir, modes, progress);
    }
    let scratch = dir.parent().unwrap_or(dir).join(super::cache::scratch_name());
    let staged = write_all(entries, &scratch, modes, progress).and_then(|_| std::fs::rename(&scratch, dir).map_err(|error| error.to_string()));
    let result = match staged {
        Ok(()) => Ok(()),
        Err(error) => {
            crate::skills::debug_log_line(&format!("Extracting MCPB in place: {error}"));
            write_twice(entries, dir, modes, progress)
        }
    };
    let _ = std::fs::remove_dir_all(&scratch);
    result
}
