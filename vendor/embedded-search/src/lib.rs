//! Entry points of the search tools compiled into the claude binary. The
//! binary's `main` runs one of them when it is started under the tool's
//! name (`ARGV0=bfs|ugrep|rg`), the way the reference's shell snapshot
//! invokes them. bfs is built for macOS and Linux, ugrep for those and
//! Windows (MSVC), ripgrep everywhere.

use std::io::Write;
use std::process::ExitCode;

// ugrep calls zstd and PCRE2 from C; naming the crates links their
// libraries although no Rust code here calls them.
#[cfg(any(target_os = "macos", target_os = "linux", target_env = "msvc"))]
extern crate pcre2_sys as _;
#[cfg(any(target_os = "macos", target_os = "linux", target_env = "msvc"))]
extern crate zstd_sys as _;

/// ripgrep 14.1.1 with PCRE2, given the arguments after the program name. The
/// status is ripgrep's (0 found, 1 not found, 2 error), with standard output
/// flushed, so the caller can `exit` with it.
pub fn rg(args: Vec<std::ffi::OsString>) -> i32 {
    let code = ripgrep::main(args);
    let _ = std::io::stdout().flush();
    (0..=255u8).find(|status| ExitCode::from(*status) == code).map_or(2, i32::from)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native {
    use std::ffi::{c_char, c_int, CString, OsString};
    use std::os::unix::ffi::OsStringExt;

    unsafe extern "C" {
        fn claude_es_bfs_main(argc: c_int, argv: *mut *mut c_char) -> c_int;
        fn claude_es_ugrep_main(argc: c_int, argv: *const *const c_char) -> c_int;
    }

    /// The tool's argv as C strings: `name` as `argv[0]`, then `args`. An
    /// argument cannot hold a NUL (`execve` passes C strings), so none is
    /// cut.
    fn c_args(name: &str, args: Vec<OsString>) -> Vec<CString> {
        std::iter::once(name.as_bytes().to_vec())
            .chain(args.into_iter().map(OsStringExt::into_vec))
            .map(|bytes| CString::new(bytes).expect("process arguments hold no NUL"))
            .collect()
    }

    /// bfs 4.1.1. The Rust runtime ignores SIGPIPE; bfs, like a `find`
    /// started from a shell, ends on it, so the default comes back first.
    pub fn bfs(args: Vec<OsString>) -> i32 {
        let args = c_args("bfs", args);
        let mut argv: Vec<*mut c_char> = args.iter().map(|arg| arg.as_ptr().cast_mut()).collect();
        argv.push(std::ptr::null_mut());
        // SAFETY: the disposition is restored before any other thread
        // exists; argv points at NUL-terminated strings that outlive the
        // call and ends with a null pointer, as `main` expects.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            claude_es_bfs_main((argv.len() - 1) as c_int, argv.as_mut_ptr())
        }
    }

    /// ugrep 7.8.4 (it sets up its own SIGPIPE, SIGINT and SIGTERM
    /// handling).
    pub fn ugrep(args: Vec<OsString>) -> i32 {
        let args = c_args("ugrep", args);
        let mut argv: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
        argv.push(std::ptr::null());
        // SAFETY: argv points at NUL-terminated strings that outlive the
        // call and ends with a null pointer, as `main` expects.
        unsafe { claude_es_ugrep_main((argv.len() - 1) as c_int, argv.as_ptr()) }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use native::{bfs, ugrep};

#[cfg(target_env = "msvc")]
mod msvc {
    use std::ffi::{c_int, OsStr, OsString};
    use std::os::windows::ffi::OsStrExt;

    unsafe extern "C" {
        fn claude_es_ugrep_wmain(argc: c_int, wargv: *const *const u16) -> c_int;
    }

    /// ugrep 7.8.4 through its `wmain`, which takes the arguments as
    /// NUL-terminated UTF-16 (it handles Ctrl-C itself).
    pub fn ugrep(args: Vec<OsString>) -> i32 {
        let wide: Vec<Vec<u16>> = std::iter::once(OsStr::new("ugrep"))
            .chain(args.iter().map(OsString::as_os_str))
            .map(|arg| arg.encode_wide().chain(std::iter::once(0)).collect())
            .collect();
        let mut wargv: Vec<*const u16> = wide.iter().map(|arg| arg.as_ptr()).collect();
        wargv.push(std::ptr::null());
        // SAFETY: wargv points at NUL-terminated wide strings that outlive
        // the call and ends with a null pointer, as `wmain` expects.
        unsafe { claude_es_ugrep_wmain((wargv.len() - 1) as c_int, wargv.as_ptr()) }
    }
}

#[cfg(target_env = "msvc")]
pub use msvc::ugrep;
