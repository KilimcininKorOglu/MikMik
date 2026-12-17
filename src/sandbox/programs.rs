//! Where the Linux sandbox finds the programs it starts (`bwrap`, `socat`):
//! the path that managed settings name, else the copy in one of the system's
//! folders of programs, even when another comes first on `PATH`, else the
//! first on `PATH`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The system's folders of programs, in the order they are tried.
pub(crate) const SYSTEM_FOLDERS: [&str; 6] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin", "/run/current-system/sw/bin", "/run/current-system/profile/bin"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Program {
    /// The managed `sandbox.*` key that names another copy.
    pub(crate) key: &'static str,
    pub(crate) name: &'static str,
}

pub(crate) const BWRAP: Program = Program { key: "bwrapPath", name: super::BWRAP };
pub(crate) const SOCAT: Program = Program { key: "socatPath", name: "socat" };

fn executable(path: &Path) -> bool {
    crate::platform::is_executable(path) && crate::platform::access_x(path)
}

/// The system copy of `name`, else the first on `path`.
pub(crate) fn find_in(name: &str, system: &[&str], path: Option<&OsStr>) -> Option<PathBuf> {
    system
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|candidate| executable(candidate))
        .or_else(|| crate::platform::which_in(name, path, None).filter(|found| executable(found)))
}

impl Program {
    fn managed_path(self, tiers: &[(String, Value)]) -> Option<&str> {
        tiers.iter().filter(|(source, _)| source == "policySettings")
            .find_map(|(_, settings)| settings.get("sandbox")?.get(self.key)?.as_str())
    }

    pub(crate) fn setting(self) -> Option<String> {
        crate::config::with_settings_sources(|tiers| self.managed_path(tiers).map(str::to_owned))
    }

    /// The copy to start: the setting when it names an executable file;
    /// with no setting, the system copy, then the first on `PATH`.
    pub(crate) fn find(self, setting: Option<&str>) -> Option<PathBuf> {
        match setting {
            Some(path) => Some(PathBuf::from(path)).filter(|path| path.is_absolute() && executable(path)),
            None => self.unconfigured(),
        }
    }

    pub(super) fn configured(self) -> Option<PathBuf> {
        self.find(self.setting().as_deref())
    }

    /// The copy found with no managed setting.
    pub(crate) fn unconfigured(self) -> Option<PathBuf> {
        find_in(self.name, &SYSTEM_FOLDERS, crate::runtime_env::var_os("PATH").as_deref())
    }

    /// What is started: the managed path as written, else the copy found,
    /// else the bare name.
    pub(crate) fn command(self) -> OsString {
        match self.setting() {
            Some(path) => OsString::from(path),
            None => self.unconfigured().map(OsString::from).unwrap_or_else(|| OsString::from(self.name)),
        }
    }
}

/// Global npm prefixes put executables in `bin` and the runtime beside it
/// in `lib/node_modules`. Never take a JVM option from a relative PATH
/// entry, a process file descriptor, or an option-bearing file name.
fn proxy_agent_on(path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path).find_map(|bin| {
        if !bin.is_absolute() || !bin.ends_with("bin") || bin.starts_with("/proc") || bin.starts_with("/dev") || super::automount::is_automount_root(&bin) {
            return None;
        }
        let prefix = crate::platform::canonicalize(bin.parent()?).ok()?;
        if prefix.starts_with("/proc") || prefix.starts_with("/dev") {
            return None;
        }
        let jar = prefix.join("lib/node_modules/@anthropic-ai/sandbox-runtime/vendor/java-proxy-agent/srt-proxy-agent.jar");
        if crate::platform::canonicalize(&jar).ok()? != jar || !jar.is_file()
            || jar.to_str()?.contains(|c: char| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '=' | '\\')) {
            return None;
        }
        // PATH is not a grant to read or run an arbitrary file. Reject an
        // install that another user could replace before the next JVM starts.
        #[cfg(unix)]
        for component in jar.ancestors() {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::symlink_metadata(component).ok()?;
            if (meta.uid() != 0 && !crate::platform::owned_by_euid(&meta))
                || (meta.mode() & 0o022 != 0 && !(meta.is_dir() && meta.mode() & 0o1000 != 0)) {
                return None;
            }
        }
        Some(jar)
    })
}

pub(super) fn proxy_agent() -> Option<&'static Path> {
    static JAR: std::sync::LazyLock<Option<PathBuf>> = std::sync::LazyLock::new(|| {
        crate::runtime_env::var_os("PATH").as_deref().and_then(proxy_agent_on)
    });
    JAR.as_deref()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn program(dir: &Path, name: &str, mode: u32) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn runtime_search_uses_the_first_global_prefix_with_a_jar() {
        let root = std::env::temp_dir().join(format!("sandbox-runtime-{}", uuid::Uuid::new_v4()));
        let mut jars = Vec::new();
        for prefix in ["one", "two"] {
            let jar = root.join(prefix).join("lib/node_modules/@anthropic-ai/sandbox-runtime/vendor/java-proxy-agent/srt-proxy-agent.jar");
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o755).create(jar.parent().unwrap()).unwrap();
            std::fs::write(&jar, "").unwrap();
            crate::platform::set_mode(&jar, 0o644).unwrap();
            jars.push(crate::platform::canonicalize(jar).unwrap());
        }
        let path = std::env::join_paths([PathBuf::from("relative/bin"), root.join("absent/bin"), root.join("two/bin"), root.join("one/bin")]).unwrap();
        assert_eq!(proxy_agent_on(&path).as_ref(), Some(&jars[1]));
        std::fs::remove_file(&jars[1]).unwrap();
        assert_eq!(proxy_agent_on(&path).as_ref(), Some(&jars[0]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_system_copy_wins_over_one_earlier_on_path() {
        let root = std::env::temp_dir().join(format!("sandbox-programs-{}", uuid::Uuid::new_v4()));
        let system = root.join("usr/bin");
        let shim = root.join("home/bin");
        let system_copy = program(&system, "bwrap", 0o755);
        let shim_copy = program(&shim, "bwrap", 0o755);
        let path = std::env::join_paths([&shim, &system]).unwrap();
        let system_dir = system.to_string_lossy().into_owned();
        assert_eq!(find_in("bwrap", &[system_dir.as_str()], Some(&path)), Some(system_copy.clone()), "a shim earlier on PATH is passed over");
        assert_eq!(find_in("bwrap", &[], Some(&path)), Some(shim_copy), "with no system copy, the first on PATH");
        std::fs::set_permissions(&system_copy, std::fs::Permissions::from_mode(0o644)).unwrap();
        let only_shim = std::env::join_paths([&shim]).unwrap();
        assert_eq!(find_in("bwrap", &[system_dir.as_str()], Some(&only_shim)), Some(shim.join("bwrap")), "a system file that cannot run is not the system's program");
        assert_eq!(find_in("socat", &[system_dir.as_str()], Some(&path)), None);
        let socat = program(&system, "socat", 0o755);
        program(&shim, "socat", 0o755);
        assert_eq!(find_in("socat", &[system_dir.as_str()], Some(&path)), Some(socat));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_managed_path_is_taken_only_when_it_can_run() {
        let root = std::env::temp_dir().join(format!("sandbox-programs-{}", uuid::Uuid::new_v4()));
        let named = program(&root, "my-bwrap", 0o755).to_string_lossy().into_owned();
        let socat = program(&root, "my-socat", 0o755);
        let settings = serde_json::json!({"sandbox":{"bwrapPath":named,"socatPath":socat}});
        let mut tiers: Vec<_> = ["userSettings", "flagSettings", "projectSettings", "localSettings"]
            .into_iter().map(|source| (source.to_owned(), settings.clone())).collect();
        for program in [BWRAP, SOCAT] {
            assert_eq!(program.managed_path(&tiers), None);
        }
        tiers.push(("policySettings".into(), settings));
        assert_eq!(BWRAP.find(BWRAP.managed_path(&tiers)), Some(PathBuf::from(&named)));
        assert_eq!(SOCAT.find(SOCAT.managed_path(&tiers)), Some(socat));
        assert_eq!(SOCAT.find(Some("relative/socat")), None);
        let plain = program(&root, "plain", 0o644).to_string_lossy().into_owned();
        assert_eq!(BWRAP.find(Some(&plain)), None, "a managed path that cannot run is not replaced by another copy");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
