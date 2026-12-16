#[cfg(unix)]
pub fn close_to_others() {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    // SAFETY: `getuid` has no preconditions.
    let uid = unsafe { libc::getuid() };
    if uid == 0 {
        return;
    }
    if crate::config::growthbook_feature("tengu_enchanted_island") == Some(serde_json::Value::Bool(false)) {
        return;
    }
    let config = crate::config::config_dir();
    for dir in [config.join("projects"), config.join("plans"), config.join("debug")] {
        // O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK on the folder itself.
        let opened = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_DIRECTORY | crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK).open(&dir);
        let Ok(file) = opened else { continue };
        let Ok(meta) = file.metadata() else { continue };
        let mode = meta.mode();
        if mode & 0o7 == 0 || meta.uid() != uid {
            continue;
        }
        let group_or_setgid = mode & 0o2020 != 0;
        let kept = mode & 0o7777 & !(if group_or_setgid { 0o7 } else { 0o77 });
        let _ = file.set_permissions(std::fs::Permissions::from_mode(kept));
    }
}

#[cfg(not(unix))]
pub fn close_to_others() {}
