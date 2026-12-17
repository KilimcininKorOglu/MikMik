#[cfg(target_os = "macos")]
pub(super) fn run(screen_reader: bool) -> Result<String, String> {
    mac::run(screen_reader)
}
#[cfg(target_os = "macos")]
pub(super) fn macos_major() -> Option<u32> {
    mac::macos_major()
}

#[cfg(target_os = "macos")]
pub(super) fn restore_interrupted(in_iterm2: bool) -> Vec<super::interrupted::Restored> {
    mac::restore_interrupted(in_iterm2)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn restore_interrupted(_in_iterm2: bool) -> Vec<super::interrupted::Restored> {
    Vec::new()
}

#[cfg(not(target_os = "macos"))]
pub(super) fn macos_major() -> Option<u32> {
    None
}

#[cfg(not(target_os = "macos"))]
pub(super) fn run(_screen_reader: bool) -> Result<String, String> {
    Err("Terminal.app settings can only be configured on macOS.".to_string())
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{CStr, CString, OsStr};
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use serde_json::{Map, Value};

    use super::super::interrupted::{restore, Backup, Progress, Restored, APPLE_TERMINAL_KEYS, ITERM2_KEYS};
    use super::super::{dim, success, warning};
    use crate::config;

    const DEFAULTS: &str = "/usr/bin/defaults";
    const PLIST_BUDDY: &str = "/usr/libexec/PlistBuddy";
    const KILLALL: &str = "/usr/bin/killall";
    const DOMAIN: &str = "com.apple.Terminal";
    const HELPER_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
    const HELPER_TIMEOUT: Duration = Duration::from_secs(60);
    const INHERITED_ENV: [&str; 2] = ["__CF_USER_TEXT_ENCODING", "TMPDIR"];

    const IN_PROGRESS_KEY: &str = "appleTerminalSetupInProgress";
    const BACKUP_PATH_KEY: &str = "appleTerminalBackupPath";
    const INSTALLED_KEY: &str = "optionAsMetaKeyInstalled";

    const ENABLED_META: &str = "- Enabled \"Use Option as Meta key\"";
    const FAILED_META: &str = "- Could not enable \"Use Option as Meta key\"";
    const DISABLED_BELL: &str = "- Disabled the audible bell";
    const FAILED_BELL: &str = "- Could not disable the audible bell";

    pub(super) fn run(screen_reader: bool) -> Result<String, String> {
        let native_newline = macos_major().is_some_and(|major| major >= 27);
        if native_newline && screen_reader {
            let mut lines = vec![
                success("No Terminal.app changes needed."),
                dim("Shift+Return already enters a newline on this macOS version, and screen-reader mode leaves the audible bell setting unchanged."),
            ];
            if let Err(error) = update_global(|object| {
                object.insert(INSTALLED_KEY.to_string(), Value::Bool(true));
            }) {
                lines.push(dim(&state_note(&error)));
            }
            return Ok(finish(lines));
        }
        let failure = if native_newline {
            "Failed to disable the audio bell for Terminal.app."
        } else {
            "Failed to enable Option as Meta key for Terminal.app."
        };
        // `$HOME` as launched (raw bytes), never a settings `env` override.
        // When it is set it is used as is, never replaced by the account's
        // home; `verify_account_home` then requires the two to match.
        let home = match config::launch_env_os("HOME") {
            Some(home) => Some(PathBuf::from(home)),
            None => account_home(),
        };
        let Some(home) = home.filter(|home| home.is_absolute()) else {
            return Err(format!(
                "{failure} Could not determine your home directory. No Terminal.app settings were changed."
            ));
        };
        let preferences = home.join("Library").join("Preferences");
        let plist = preferences.join("com.apple.Terminal.plist");
        let mut backup_os = plist.clone().into_os_string();
        backup_os.push(".bak");
        let mut setup = Setup {
            home,
            backup: PathBuf::from(backup_os),
            plist,
            native_newline,
            screen_reader,
            marked: false,
            notes: Vec::new(),
        };
        // Held until the run has committed or rolled back, so concurrent runs
        // never share or restore each other's backup.
        let _lock = match setup.preflight(&preferences) {
            Ok(lock) => lock,
            Err(detail) => {
                let mut message = format!("{failure} {detail} No Terminal.app settings were changed.");
                setup.append_notes(&mut message);
                return Err(message);
            }
        };
        match setup.configure() {
            Ok(text) => Ok(text),
            Err(problem) => {
                let mut message = failure.to_string();
                if let Some(detail) = problem.detail {
                    message.push(' ');
                    message.push_str(&detail);
                }
                message.push(' ');
                message.push_str(&setup.restore());
                setup.append_notes(&mut message);
                Err(message)
            }
        }
    }

    pub(super) fn restore_interrupted(in_iterm2: bool) -> Vec<Restored> {
        let root = config::read_global_root();
        let iterm = Progress::read(&root, ITERM2_KEYS);
        let apple = Progress::read(&root, APPLE_TERMINAL_KEYS);
        let iterm_due = in_iterm2 && iterm.in_progress;
        if !iterm_due && !apple.in_progress {
            return Vec::new();
        }
        let home = match config::launch_env_os("HOME") {
            Some(home) => PathBuf::from(home),
            None => match account_home() {
                Some(home) => home,
                None => return Vec::new(),
            },
        };
        if !home.is_absolute() || verify_account_home(&home).is_err() {
            return Vec::new();
        }
        let preferences = home.join("Library").join("Preferences");
        let Ok(_lock) = lock_directory(&preferences) else {
            return Vec::new();
        };
        let backup = |path: &Path| match path.parent() == Some(preferences.as_path()) {
            true => match existing_file(path) {
                Ok(true) => Backup::Present,
                Ok(false) => Backup::Missing,
                Err(_) => Backup::Unsafe,
            },
            false => match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Backup::Missing,
                _ => Backup::Unsafe,
            },
        };
        let clear = |key: &'static str| {
            let _ = update_global(|object| {
                object.insert(key.to_string(), Value::Bool(false));
            });
        };
        let mut out = Vec::new();
        if iterm_due {
            let live = preferences.join("com.googlecode.iterm2.plist");
            let outcome = restore(
                &iterm,
                backup,
                |path| existing_file(&live).is_ok() && std::fs::copy(path, &live).is_ok(),
                || clear(ITERM2_KEYS.0),
            );
            out.push(Restored { app: "iTerm2", domain: "com.googlecode.iterm2", outcome });
        }
        if apple.in_progress {
            let setup = Setup {
                home: home.clone(),
                plist: preferences.join("com.apple.Terminal.plist"),
                backup: PathBuf::new(),
                native_newline: false,
                screen_reader: false,
                marked: false,
                notes: Vec::new(),
            };
            let outcome = restore(
                &apple,
                backup,
                |path| {
                    let imported = setup.helper(DEFAULTS, &[OsStr::new("import"), OsStr::new(DOMAIN), path.as_os_str()]);
                    if !matches!(imported, Ok(true)) {
                        return false;
                    }
                    let _ = setup.run_helper(KILLALL, &[OsStr::new("cfprefsd")]);
                    true
                },
                || clear(APPLE_TERMINAL_KEYS.0),
            );
            out.push(Restored { app: "Terminal.app", domain: DOMAIN, outcome });
        }
        out
    }

    struct Problem {
        detail: Option<String>,
    }

    impl Problem {
        fn quiet() -> Self {
            Problem { detail: None }
        }

        fn detail(text: String) -> Self {
            Problem { detail: Some(text) }
        }
    }

    struct ProfileResult {
        name: String,
        meta: Option<bool>,
        bell: Option<bool>,
    }

    struct Setup {
        home: PathBuf,
        plist: PathBuf,
        backup: PathBuf,
        native_newline: bool,
        screen_reader: bool,
        marked: bool,
        notes: Vec<String>,
    }

    impl Setup {
        fn configure(&mut self) -> Result<String, Problem> {
            // `preflight` refused a backup path that is not valid UTF-8.
            let backup_text = self.backup.to_string_lossy().into_owned();

            let exported = self.helper(DEFAULTS, &[OsStr::new("export"), OsStr::new(DOMAIN), self.plist.as_os_str()]);
            if !matches!(exported, Ok(true)) {
                return Err(Problem::quiet());
            }
            match existing_file(&self.plist) {
                Ok(true) => {}
                Ok(false) => return Err(Problem::quiet()),
                Err(detail) => return Err(Problem::detail(detail)),
            }
            let backed_up = self.helper(DEFAULTS, &[OsStr::new("export"), OsStr::new(DOMAIN), self.backup.as_os_str()]);
            if !matches!(backed_up, Ok(true)) || !matches!(existing_file(&self.backup), Ok(true)) {
                return Err(Problem::detail(format!(
                    "Could not write the backup to {}.",
                    self.backup.display()
                )));
            }
            update_global(|object| {
                object.insert(IN_PROGRESS_KEY.to_string(), Value::Bool(true));
                object.insert(BACKUP_PATH_KEY.to_string(), Value::String(backup_text));
            })
            .map_err(|error| {
                Problem::detail(format!(
                    "Could not record the backup in {}: {error}.",
                    config::global_config_path().display()
                ))
            })?;
            self.marked = true;

            let default_profile = self.read_profile("Default Window Settings")?;
            let startup_profile = self.read_profile("Startup Window Settings")?;
            let mut names = vec![default_profile];
            if startup_profile != names[0] {
                names.push(startup_profile);
            }

            let results: Vec<ProfileResult> = names
                .into_iter()
                .map(|name| {
                    let meta = (!self.native_newline)
                        .then(|| self.set_key(&name, "useOptionAsMetaKey", "bool", "true"));
                    let bell = (!self.screen_reader).then(|| self.set_key(&name, "Bell", "bool", "false"));
                    ProfileResult { name, meta, bell }
                })
                .collect();
            let updated = results
                .iter()
                .any(|result| result.meta == Some(true) || result.bell == Some(true));
            if !updated {
                return Err(Problem::quiet());
            }

            if let Err(error) = self.run_helper(KILLALL, &[OsStr::new("cfprefsd")]) {
                return Err(Problem::detail(format!(
                    "Could not reload Terminal.app preferences: {error}."
                )));
            }

            let mut lines = vec![success("Configured Terminal.app settings:")];
            if !self.native_newline {
                lines.push(outcome_line(&results, |result| result.meta, ENABLED_META, FAILED_META));
            }
            if self.screen_reader {
                lines.push(dim("- Left the audible bell setting unchanged (screen-reader mode uses it)"));
            } else {
                lines.push(outcome_line(&results, |result| result.bell, DISABLED_BELL, FAILED_BELL));
            }
            if self.native_newline {
                lines.push(dim("Shift+Return will now enter a newline."));
            } else if results.iter().any(|result| result.meta == Some(true)) {
                lines.push(dim("Option+Enter will now enter a newline."));
            }
            lines.push(dim("You must restart Terminal.app for changes to take effect."));
            for note in &self.notes {
                lines.push(dim(note));
            }
            // Recorded only when a newline binding now works, so tips never
            // advertise Option+Enter after it failed on every profile.
            let installed = self.native_newline || results.iter().any(|result| result.meta == Some(true));
            if let Err(error) = self.complete(installed) {
                lines.push(dim(&state_note(&error)));
            }
            Ok(finish(lines))
        }

        fn preflight(&mut self, preferences: &Path) -> Result<File, String> {
            verify_account_home(&self.home)?;
            if self.backup.to_str().is_none() {
                return Err(format!("The backup path {} is not valid UTF-8.", self.backup.display()));
            }
            let lock = lock_directory(preferences)?;
            existing_file(&self.plist)?;
            existing_file(&self.backup)?;
            self.keep_unfinished_backup()?;
            Ok(lock)
        }

        fn keep_unfinished_backup(&mut self) -> Result<(), String> {
            let mut unfinished = None;
            config::transact_global(|root| {
                if root.get(IN_PROGRESS_KEY).and_then(Value::as_bool) == Some(true) {
                    unfinished = root
                        .get(BACKUP_PATH_KEY)
                        .and_then(Value::as_str)
                        .filter(|path| !path.is_empty())
                        .map(PathBuf::from);
                }
                Ok(())
            })
            .map_err(|error| {
                format!("Could not read {}: {error:#}.", config::global_config_path().display())
            })?;
            let Some(unfinished) = unfinished else {
                return Ok(());
            };
            // `preflight` checked our backup is absent or a regular file.
            let ours = match std::fs::symlink_metadata(&self.backup) {
                Ok(meta) => Some(meta),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(format!("Could not inspect {}: {error}.", self.backup.display())),
            };
            // The recorded path may spell our backup differently (another
            // `$HOME` spelling, a symlinked directory or a symlink to it), so
            // identity is decided by device and inode, following symlinks.
            let recorded = match std::fs::metadata(&unfinished) {
                Ok(meta) => Some(meta),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(format!(
                        "Could not inspect the backup from an earlier unfinished setup at {}: {error}.",
                        unfinished.display()
                    ))
                }
            };
            let same_file = matches!(
                (&ours, &recorded),
                (Some(ours), Some(recorded)) if ours.dev() == recorded.dev() && ours.ino() == recorded.ino()
            );
            if !same_file {
                if recorded.is_some() {
                    self.notes.push(format!(
                        "The backup from an earlier unfinished Terminal.app setup was left at {}.",
                        unfinished.display()
                    ));
                }
                return Ok(());
            }
            let from = CString::new(self.backup.as_os_str().as_bytes())
                .map_err(|_| format!("The backup path {} contains a NUL byte.", self.backup.display()))?;
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or(0);
            for attempt in 0..100u32 {
                let mut name = self.backup.clone().into_os_string();
                name.push(format!(".unrestored-{stamp}"));
                if attempt > 0 {
                    name.push(format!("-{attempt}"));
                }
                let kept = PathBuf::from(name);
                let to = CString::new(kept.as_os_str().as_bytes())
                    .map_err(|_| format!("The path {} contains a NUL byte.", kept.display()))?;
                // One atomic rename that fails with EEXIST instead of
                // replacing an existing name, so no file is ever overwritten.
                // SAFETY: both pointers are NUL-terminated and outlive the call.
                if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
                    self.notes.push(format!(
                        "Kept the backup from an earlier unfinished Terminal.app setup at {}.",
                        kept.display()
                    ));
                    return Ok(());
                }
                let error = std::io::Error::last_os_error();
                if crate::platform::errno(&error) == Some(libc::EEXIST) {
                    continue;
                }
                return Err(format!(
                    "Could not keep the backup from an earlier unfinished setup at {}: {error}.",
                    self.backup.display()
                ));
            }
            Err(format!(
                "Could not find a free name to keep the backup from an earlier unfinished setup at {}.",
                self.backup.display()
            ))
        }

        fn append_notes(&self, message: &mut String) {
            for note in &self.notes {
                message.push(' ');
                message.push_str(note);
            }
        }

        fn read_profile(&self, key: &str) -> Result<String, Problem> {
            let output = self
                .run_helper(DEFAULTS, &[OsStr::new("read"), OsStr::new(DOMAIN), OsStr::new(key)])
                .map_err(|_| Problem::quiet())?;
            if !output.ok {
                return Err(Problem::quiet());
            }
            let Ok(text) = String::from_utf8(output.stdout) else {
                return Err(Problem::detail("The Terminal.app profile name is not valid UTF-8.".to_string()));
            };
            let name = text.strip_suffix('\n').unwrap_or(text.as_str());
            if name.trim().is_empty() {
                return Err(Problem::quiet());
            }
            if !editable_profile_name(name) {
                return Err(Problem::detail(format!(
                    "The Terminal.app profile name {name:?} cannot be edited safely."
                )));
            }
            Ok(name.to_string())
        }

        fn set_key(&self, profile: &str, key: &str, kind: &str, value: &str) -> bool {
            self.plist_buddy(&format!("Add :'Window Settings':'{profile}':{key} {kind} {value}"))
                || self.plist_buddy(&format!("Set :'Window Settings':'{profile}':{key} {value}"))
        }

        fn plist_buddy(&self, command: &str) -> bool {
            matches!(
                self.helper(PLIST_BUDDY, &[OsStr::new("-c"), OsStr::new(command), self.plist.as_os_str()]),
                Ok(true)
            )
        }

        fn restore(&mut self) -> String {
            const NO_BACKUP: &str = "No backup was available to restore from.";
            if !self.marked {
                return NO_BACKUP.to_string();
            }
            if !matches!(existing_file(&self.backup), Ok(true)) {
                return match self.complete(false) {
                    Ok(()) => NO_BACKUP.to_string(),
                    Err(error) => format!("{NO_BACKUP} {}", state_note(&error)),
                };
            }
            let imported = self.helper(DEFAULTS, &[OsStr::new("import"), OsStr::new(DOMAIN), self.backup.as_os_str()]);
            if !matches!(imported, Ok(true)) {
                return format!(
                    "Restoring from backup failed, try manually with: defaults import com.apple.Terminal {}",
                    self.backup.display()
                );
            }
            let _ = self.run_helper(KILLALL, &[OsStr::new("cfprefsd")]);
            match self.complete(false) {
                Ok(()) => "Your settings have been restored from backup.".to_string(),
                Err(error) => format!("Your settings have been restored from backup. {}", state_note(&error)),
            }
        }

        fn complete(&mut self, installed: bool) -> Result<(), String> {
            update_global(|object| {
                object.insert(IN_PROGRESS_KEY.to_string(), Value::Bool(false));
                if installed {
                    object.insert(INSTALLED_KEY.to_string(), Value::Bool(true));
                }
            })?;
            self.marked = false;
            Ok(())
        }

        fn helper(&self, program: &str, args: &[&OsStr]) -> Result<bool, String> {
            self.run_helper(program, args).map(|output| output.ok)
        }

        fn run_helper(&self, program: &str, args: &[&OsStr]) -> Result<HelperOutput, String> {
            let mut command = crate::platform::command(program);
            command
                .args(args)
                .env_clear()
                .env("PATH", HELPER_PATH)
                .env("HOME", &self.home)
                .current_dir("/")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for key in INHERITED_ENV {
                if let Some(value) = crate::runtime_env::var_os(key) {
                    command.env(key, value);
                }
            }
            let mut child = command.spawn().map_err(|error| format!("could not run {program}: {error}"))?;
            let stdout = drain(child.stdout.take());
            let stderr = drain(child.stderr.take());
            let deadline = Instant::now() + HELPER_TIMEOUT;
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("{program} did not finish within {} seconds", HELPER_TIMEOUT.as_secs()));
                    }
                    Err(error) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("could not wait for {program}: {error}"));
                    }
                }
            };
            let stdout = stdout.join().unwrap_or_default();
            let _ = stderr.join();
            Ok(HelperOutput { ok: status.success(), stdout })
        }
    }

    struct HelperOutput {
        ok: bool,
        stdout: Vec<u8>,
    }

    fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    }

    fn existing_file(path: &Path) -> Result<bool, String> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(format!("Could not inspect {}: {error}.", path.display())),
        };
        if meta.file_type().is_symlink() {
            Err(format!("Refusing to write through the symlink {}.", path.display()))
        } else if !meta.is_file() {
            Err(format!("Refusing to replace {}, which is not a regular file.", path.display()))
        } else if meta.uid() != euid() {
            Err(format!("Refusing to replace {}, which is owned by another user.", path.display()))
        } else if meta.nlink() > 1 {
            Err(format!("Refusing to replace {}, which has other hard links.", path.display()))
        } else {
            Ok(true)
        }
    }

    fn editable_profile_name(name: &str) -> bool {
        !name.is_empty()
            && name.trim() == name
            && !name
                .chars()
                .any(|c| c.is_control() || matches!(c, '\'' | '"' | '\\' | ':'))
    }

    fn outcome_line(
        results: &[ProfileResult],
        step: impl Fn(&ProfileResult) -> Option<bool>,
        done: &str,
        none: &str,
    ) -> String {
        let failed: Vec<&str> = results
            .iter()
            .filter(|result| step(*result) == Some(false))
            .map(|result| result.name.as_str())
            .collect();
        if failed.is_empty() {
            success(done)
        } else if failed.len() == results.len() {
            warning(none)
        } else {
            success(&format!("{done} (failed for profile \"{}\")", failed.join("\", \"")))
        }
    }

    fn state_note(error: &str) -> String {
        format!(
            "Could not update Terminal.app setup state in {}: {error}",
            config::global_config_path().display()
        )
    }

    fn finish(lines: Vec<String>) -> String {
        let mut text = lines.join("\n");
        text.push('\n');
        text
    }

    fn update_global(edit: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
        config::transact_global(|root| {
            let object = root
                .as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("global config is not a JSON object"))?;
            edit(object);
            Ok(())
        })
        .map_err(|error| format!("{error:#}"))
    }

    fn verify_account_home(home: &Path) -> Result<(), String> {
        let account = account_home().ok_or_else(|| "Could not look up your account's home directory.".to_string())?;
        let same = matches!(
            (crate::platform::canonicalize(home), crate::platform::canonicalize(&account)),
            (Ok(home), Ok(account)) if home == account
        );
        if same {
            Ok(())
        } else {
            Err(format!(
                "HOME ({}) is not your account's home directory ({}), where Terminal.app keeps its preferences.",
                home.display(),
                account.display()
            ))
        }
    }

    fn account_home() -> Option<PathBuf> {
        let mut buffer = vec![0 as libc::c_char; 4096];
        loop {
            // SAFETY: passwd is plain data that getpwuid_r fills; `buffer`
            // outlives every pointer it stores there, which are read below.
            let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
            let mut found: *mut libc::passwd = std::ptr::null_mut();
            let status = unsafe {
                libc::getpwuid_r(euid(), &mut entry, buffer.as_mut_ptr(), buffer.len(), &mut found)
            };
            if status == libc::ERANGE && buffer.len() < 1 << 20 {
                buffer.resize(buffer.len() * 2, 0);
                continue;
            }
            if status != 0 || found.is_null() || entry.pw_dir.is_null() {
                return None;
            }
            // SAFETY: pw_dir points into `buffer`, NUL-terminated.
            let dir = unsafe { CStr::from_ptr(entry.pw_dir) };
            let dir = PathBuf::from(OsStr::from_bytes(dir.to_bytes()));
            return dir.is_absolute().then_some(dir);
        }
    }

    fn lock_directory(dir: &Path) -> Result<File, String> {
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(crate::platform::O_DIRECTORY | crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC)
            .open(dir)
            .map_err(|error| format!("Could not open {}: {error}.", dir.display()))?;
        let held = handle
            .metadata()
            .map_err(|error| format!("Could not inspect {}: {error}.", dir.display()))?;
        if !held.is_dir() || held.uid() != euid() {
            return Err(format!(
                "Refusing to write into {}, which is not a directory you own.",
                dir.display()
            ));
        }
        // SAFETY: the descriptor stays open for the life of `handle`, and
        // closing it releases the lock.
        if unsafe { libc::flock(handle.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            return Err(if crate::platform::errno(&error) == Some(libc::EWOULDBLOCK) {
                "Another /terminal-setup run is already changing Terminal.app settings.".to_string()
            } else {
                format!("Could not lock {}: {error}.", dir.display())
            });
        }
        // The name must still lead to the locked directory.
        match std::fs::symlink_metadata(dir) {
            Ok(current) if current.dev() == held.dev() && current.ino() == held.ino() => Ok(handle),
            _ => Err(format!("{} changed while it was being locked.", dir.display())),
        }
    }

    fn euid() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    pub(super) fn macos_major() -> Option<u32> {
        // SAFETY: utsname is plain bytes; uname fills it or returns non-zero.
        let mut names: libc::utsname = unsafe { std::mem::zeroed() };
        if unsafe { libc::uname(&mut names) } != 0 {
            return None;
        }
        // SAFETY: uname NUL-terminates `release` on success.
        let release = unsafe { CStr::from_ptr(names.release.as_ptr()) }.to_str().ok()?;
        from_darwin(release)
    }

    pub(super) fn from_darwin(release: &str) -> Option<u32> {
        let (major, _) = release.split_once('.')?;
        if major.is_empty() || !major.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let major = major.parse::<u32>().ok()?;
        Some(if major <= 24 { major.saturating_sub(9) } else { major.max(26) })
    }

    #[cfg(test)]
    mod tests {
        use super::from_darwin;

        #[test]
        fn darwin_releases_map_the_way_the_reference_maps_them() {
            assert_eq!(from_darwin("23.4.0"), Some(14));
            assert_eq!(from_darwin("24.1.0"), Some(15));
            assert_eq!(from_darwin("25.0.0"), Some(26));
            assert_eq!(from_darwin("27.2.0"), Some(27));
            assert_eq!(from_darwin("x.1"), None);
        }
    }
}
