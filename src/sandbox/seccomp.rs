use std::ffi::OsString;
use std::path::PathBuf;

pub(crate) const ARGV0: &str = "apply-seccomp";

#[cfg(target_os = "linux")]
mod filter {
    // `struct seccomp_data`: nr at 0, arch at 4, args[0] at 16 (its low
    // word first on these little-endian targets).
    const NR: u32 = 0;
    const ARCH: u32 = 4;
    const ARG0_LOW: u32 = 16;
    const LD_W_ABS: u16 = 0x20;
    const JEQ_K: u16 = 0x15;
    const JGE_K: u16 = 0x35;
    const RET_K: u16 = 0x06;
    const RET_ALLOW: u32 = 0x7fff_0000;
    const RET_KILL_PROCESS: u32 = 0x8000_0000;
    const RET_ERRNO: u32 = 0x0005_0000;
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;
    #[cfg(target_arch = "x86_64")]
    const SOCKET: u32 = 41;
    #[cfg(target_arch = "aarch64")]
    const SOCKET: u32 = 198;
    const X32_BIT: u32 = 0x4000_0000;

    const fn op(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter { code, jt, jf, k }
    }

    pub(super) const FULL: [libc::sock_filter; 10] = [
        op(LD_W_ABS, 0, 0, ARCH),
        op(JEQ_K, 0, 7, AUDIT_ARCH),
        op(LD_W_ABS, 0, 0, NR),
        op(JGE_K, 5, 0, if cfg!(target_arch = "x86_64") { X32_BIT } else { u32::MAX }),
        op(JEQ_K, 0, 2, SOCKET),
        op(LD_W_ABS, 0, 0, ARG0_LOW),
        op(JEQ_K, 1, 0, libc::AF_UNIX as u32),
        op(RET_K, 0, 0, RET_ALLOW),
        op(RET_K, 0, 0, RET_ERRNO | libc::EPERM as u32),
        op(RET_K, 0, 0, RET_KILL_PROCESS),
    ];

    pub(super) fn install() -> Result<(), &'static str> {
        // SAFETY: plain prctl calls on this thread with a filter that lives
        // for the call.
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err("apply-seccomp: prctl(PR_SET_NO_NEW_PRIVS)");
            }
            let program = libc::sock_fprog { len: FULL.len() as u16, filter: FULL.as_ptr() as *mut libc::sock_filter };
            if libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program as *const libc::sock_fprog, 0, 0) != 0 {
                return Err("apply-seccomp: prctl(PR_SET_SECCOMP)");
            }
        }
        Ok(())
    }
}

pub(crate) fn supported() -> bool {
    cfg!(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))
}

pub(crate) fn helper(allow_all_unix_sockets: bool) -> Option<PathBuf> {
    if allow_all_unix_sockets || !supported() {
        return None;
    }
    std::env::current_exe().ok()
}

pub(crate) fn main(args: Vec<OsString>) -> ! {
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        use std::os::unix::process::CommandExt;
        let name = args.first().map(|arg| arg.to_string_lossy().into_owned()).unwrap_or_else(|| ARGV0.into());
        let Some(program) = args.get(1) else {
            eprintln!("Usage: {name} <command> [args...]");
            std::process::exit(1);
        };
        if let Err(what) = filter::install() {
            eprintln!("{what}: {}", std::io::Error::last_os_error());
            std::process::exit(1);
        }
        let error = std::process::Command::new(program).args(&args[2..]).env_remove("ARGV0").exec();
        eprintln!("apply-seccomp: execvp: {error}");
        std::process::exit(1);
    }
    #[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
    {
        let _ = args;
        eprintln!("apply-seccomp: not supported on this platform");
        std::process::exit(1);
    }
}

#[cfg(all(test, target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod tests {
    use super::*;

    #[test]
    fn the_filter_refuses_unix_sockets_and_nothing_else() {
        // SAFETY: the child only makes system calls and `_exit`s.
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            let code = unsafe {
                if filter::install().is_err() {
                    10
                } else {
                    let unix = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
                    let refused = unix < 0 && *libc::__errno_location() == libc::EPERM;
                    let inet = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
                    if !refused { 11 } else if inet < 0 { 12 } else { 0 }
                }
            };
            unsafe { libc::_exit(code) };
        }
        let mut status = 0;
        // SAFETY: waiting on our own child.
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(libc::WIFEXITED(status), "status {status}");
        assert_eq!(libc::WEXITSTATUS(status), 0);
    }

    #[test]
    fn every_jump_lands_inside_the_program() {
        for (index, op) in filter::FULL.iter().enumerate() {
            if op.code == 0x15 || op.code == 0x35 {
                assert!(index + 1 + (op.jt.max(op.jf) as usize) < filter::FULL.len(), "{index}");
            }
        }
        assert!(helper(true).is_none(), "allowAllUnixSockets skips the filter");
        assert!(helper(false).is_some());
    }

    #[test]
    fn runs_as_the_helper() {
        if crate::runtime_env::var_os("ARGV0").as_deref() != Some(std::ffi::OsStr::new(ARGV0)) {
            return;
        }
        let args: Vec<String> = serde_json::from_str(&crate::runtime_env::var("SECCOMP_E2E_ARGS").unwrap()).unwrap();
        main(args.into_iter().map(OsString::from).collect());
    }

    #[test]
    fn a_command_in_bubblewrap_cannot_open_a_unix_socket() {
        let policy = crate::sandbox::Policy { enabled: true, ..Default::default() };
        if !policy.available() {
            eprintln!("skipped: no usable bubblewrap here");
            return;
        }
        let Some(perl) = crate::platform::which("perl") else {
            eprintln!("skipped: no perl to open the sockets");
            return;
        };
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap();
        let prefix = crate::sandbox::bubblewrap_prefix(&policy, &cwd, &[], None);
        let dash = prefix.iter().rposition(|arg| arg == "--").unwrap();
        let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        assert_eq!(prefix.get(dash + 1), Some(&exe), "the command starts through the helper");
        let mut argv: Vec<String> = prefix[..=dash].to_vec();
        argv.extend([exe, "--exact".into(), "sandbox::seccomp::tests::runs_as_the_helper".into(), "--nocapture".into(), "--test-threads=1".into()]);
        let script = r#"use Socket; if (socket(my $s, AF_UNIX, SOCK_STREAM, 0)) { print "opened\n" } else { print((($!+0) == 1 ? "EPERM" : "other:$!") . "\n") } socket(my $t, AF_INET, SOCK_STREAM, 0) and print "inet\n";"#;
        let args = serde_json::json!([ARGV0, perl.to_string_lossy(), "-e", script]);
        let out = std::process::Command::new(crate::sandbox::scrub::bwrap_command()).args(&argv).env("SECCOMP_E2E_ARGS", args.to_string()).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("EPERM\ninet\n"), "stdout: {stdout}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
    }
}
