#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn quote_cmd_arg(arg: &str, out: &mut String) {
    if arg.is_empty() {
        out.push_str("\"\"");
        return;
    }
    if !arg.contains([' ', '\t', '"']) {
        out.push_str(arg);
        return;
    }
    if !arg.contains(['"', '\\']) {
        out.push('"');
        out.push_str(arg);
        out.push('"');
        return;
    }
    let mut reversed = String::with_capacity(arg.len() + 8);
    reversed.push('"');
    let mut quote_hit = true;
    for c in arg.chars().rev() {
        reversed.push(c);
        if quote_hit && c == '\\' {
            reversed.push('\\');
        } else if c == '"' {
            quote_hit = true;
            reversed.push('\\');
        } else {
            quote_hit = false;
        }
    }
    reversed.push('"');
    out.extend(reversed.chars().rev());
}

#[cfg(windows)]
pub(crate) use conpty::{spawn, Pty};

#[cfg(windows)]
mod conpty {
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::{Path, PathBuf};
    use std::process::ExitStatus;
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Console::{ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON};
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, InitializeProcThreadAttributeList, TerminateProcess,
        UpdateProcThreadAttribute, WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    };

    struct Owned(HANDLE);

    // SAFETY: a kernel handle may be used and closed from any thread.
    unsafe impl Send for Owned {}
    // SAFETY: as above; the calls made on it are thread-safe in the kernel.
    unsafe impl Sync for Owned {}

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: an open handle this value owns.
            unsafe { CloseHandle(self.0) };
        }
    }

    impl Owned {
        fn into_file(self) -> File {
            let handle = self.0;
            std::mem::forget(self);
            // SAFETY: an open pipe handle nothing else owns.
            unsafe { File::from_raw_handle(handle) }
        }
    }

    fn pipe() -> io::Result<(Owned, Owned)> {
        let (mut read, mut write): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: valid out pointers; default (non-inheritable) security.
        if unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((Owned(read), Owned(write)))
    }

    fn size(cols: u16, rows: u16) -> COORD {
        COORD { X: cols.clamp(1, i16::MAX as u16) as i16, Y: rows.clamp(1, i16::MAX as u16) as i16 }
    }

    fn hresult(result: i32) -> io::Result<()> {
        if result < 0 {
            // An `HRESULT_FROM_WIN32` carries the Win32 code in its low word.
            let code = if (result as u32) >> 16 == 0x8007 { result & 0xffff } else { result };
            return Err(io::Error::from_raw_os_error(code));
        }
        Ok(())
    }

    pub(crate) struct Pty {
        console: Mutex<Option<HPCON>>,
        process: Owned,
        pid: u32,
    }

    impl Pty {
        pub(crate) fn id(&self) -> u32 {
            self.pid
        }

        pub(crate) fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
            let console = self.console.lock().unwrap_or_else(|error| error.into_inner());
            let Some(console) = *console else { return Ok(()) };
            // SAFETY: a live pseudo-console.
            hresult(unsafe { ResizePseudoConsole(console, size(cols, rows)) })
        }

        pub(crate) fn kill(&self) -> io::Result<()> {
            // SAFETY: the process handle this value owns.
            if unsafe { TerminateProcess(self.process.0, 1) } == 0 {
                let error = io::Error::last_os_error();
                // A process that already ended refuses: that is not a failure.
                if self.try_wait()?.is_some() {
                    return Ok(());
                }
                return Err(error);
            }
            Ok(())
        }

        fn exit_code(&self) -> io::Result<u32> {
            let mut code = 0u32;
            // SAFETY: the process handle and a valid out pointer.
            if unsafe { GetExitCodeProcess(self.process.0, &mut code) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(code)
        }

        pub(crate) fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
            // SAFETY: polls the process handle.
            match unsafe { WaitForSingleObject(self.process.0, 0) } {
                WAIT_OBJECT_0 => {}
                WAIT_FAILED => return Err(io::Error::last_os_error()),
                _ => return Ok(None),
            }
            Ok(Some(std::os::windows::process::ExitStatusExt::from_raw(self.exit_code()?)))
        }

        pub(crate) fn wait(&self) -> io::Result<ExitStatus> {
            // SAFETY: waits on the process handle.
            if unsafe { WaitForSingleObject(self.process.0, INFINITE) } == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(std::os::windows::process::ExitStatusExt::from_raw(self.exit_code()?))
        }

        pub(crate) fn close(&self) {
            let console = self.console.lock().unwrap_or_else(|error| error.into_inner()).take();
            if let Some(console) = console {
                // SAFETY: a live pseudo-console, closed once.
                unsafe { ClosePseudoConsole(console) };
            }
        }
    }

    impl Drop for Pty {
        fn drop(&mut self) {
            self.close();
        }
    }

    fn program_path(program: &str) -> PathBuf {
        if program.contains(['\\', '/']) || Path::new(program).is_absolute() {
            return PathBuf::from(program);
        }
        crate::platform::which(program).unwrap_or_else(|| PathBuf::from(program))
    }

    fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub(crate) fn spawn(program: &str, args: &[String], cols: u16, rows: u16) -> io::Result<(Pty, File, File)> {
        let mut list_size = 0usize;
        // SAFETY: the null-list size query fails with ERROR_INSUFFICIENT_BUFFER
        // and reports the required byte count.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut list_size) };
        if list_size == 0 {
            return Err(io::Error::last_os_error());
        }
        // The opaque list stores pointer-sized fields. Round the allocation
        // up to whole words, keeping the Win32 size argument in bytes.
        let mut list = vec![0usize; list_size.div_ceil(std::mem::size_of::<usize>())];
        let attributes = list.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;

        let (input_read, input_write) = pipe()?;
        let (output_read, output_write) = pipe()?;
        let mut console: HPCON = 0;
        // SAFETY: two open pipe ends and a valid out pointer; the console
        // duplicates the ends it keeps.
        hresult(unsafe { CreatePseudoConsole(size(cols, rows), input_read.0, output_write.0, 0, &mut console) })?;
        drop((input_read, output_write));
        let pty = |process: Owned, pid: u32| Pty { console: Mutex::new(Some(console)), process, pid };

        // SAFETY: the aligned buffer stays live through DeleteProcThreadAttributeList.
        if unsafe { InitializeProcThreadAttributeList(attributes, 1, 0, &mut list_size) } == 0 {
            let error = io::Error::last_os_error();
            // SAFETY: the console made above, not yet attached to anything.
            unsafe { ClosePseudoConsole(console) };
            return Err(error);
        }
        // SAFETY: the list initialised above; the attribute's value is the
        // console handle itself.
        let attached = unsafe {
            UpdateProcThreadAttribute(
                attributes,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console as *const core::ffi::c_void,
                std::mem::size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        let started = (|| {
            if attached == 0 {
                return Err(io::Error::last_os_error());
            }
            let application = program_path(program);
            let mut line = String::new();
            super::quote_cmd_arg(&application.to_string_lossy(), &mut line);
            for arg in args {
                line.push(' ');
                super::quote_cmd_arg(arg, &mut line);
            }
            let application = wide(application.as_os_str());
            let mut line = wide(std::ffi::OsStr::new(&line));
            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            // No standard handles: the child reads and writes the console,
            // whatever this process's own are redirected to.
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.lpAttributeList = attributes;
            let mut info = PROCESS_INFORMATION::default();
            // SAFETY: NUL-terminated strings that outlive the call, a full
            // `STARTUPINFOEXW` and a valid out pointer; no handle is inherited
            // and the environment and folder are this process's.
            let created = unsafe {
                CreateProcessW(
                    application.as_ptr(),
                    line.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                    std::ptr::null(),
                    std::ptr::null(),
                    &startup.StartupInfo,
                    &mut info,
                )
            };
            if created == 0 {
                return Err(io::Error::last_os_error());
            }
            drop(Owned(info.hThread));
            Ok((Owned(info.hProcess), info.dwProcessId))
        })();
        // SAFETY: the list initialised above, no longer needed once the
        // process exists.
        unsafe { DeleteProcThreadAttributeList(attributes) };
        match started {
            Ok((process, pid)) => Ok((pty(process, pid), output_read.into_file(), input_write.into_file())),
            Err(error) => {
                // SAFETY: the console made above, attached to nothing.
                unsafe { ClosePseudoConsole(console) };
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::quote_cmd_arg;

    fn quoted(arg: &str) -> String {
        let mut out = String::new();
        quote_cmd_arg(arg, &mut out);
        out
    }

    #[test]
    fn pty_command_line_quotes_arguments_as_libuv_does() {
        assert_eq!(quoted(""), "\"\"");
        assert_eq!(quoted("plain"), "plain");
        assert_eq!(quoted(r"hello\world"), r"hello\world");
        assert_eq!(quoted(r"hello\\world"), r"hello\\world");
        assert_eq!(quoted("hello world"), "\"hello world\"");
        assert_eq!(quoted("hello\"world"), r#""hello\"world""#);
        assert_eq!(quoted("hello\"\"world"), r#""hello\"\"world""#);
        assert_eq!(quoted(r#"hello\"world"#), r#""hello\\\"world""#);
        assert_eq!(quoted(r#"hello\\"world"#), r#""hello\\\\\"world""#);
        assert_eq!(quoted(r"hello world\"), r#""hello world\\""#);
        assert_eq!(quoted(r"C:\Program Files\claude.exe"), r#""C:\Program Files\claude.exe""#);
    }

    #[cfg(windows)]
    #[test]
    fn pty_conpty_session_output_reads_back() {
        use std::io::Read;
        let comspec = crate::runtime_env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".into());
        let (pty, mut output, _input) = super::spawn(&comspec, &["/d".into(), "/c".into(), "echo pty-ready".into()], 80, 24).expect("spawn");
        let reader = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut buffer = [0u8; 4096];
            while let Ok(read) = output.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                seen.extend_from_slice(&buffer[..read]);
            }
            seen
        });
        let status = pty.wait().expect("wait");
        pty.close();
        let seen = String::from_utf8_lossy(&reader.join().unwrap()).into_owned();
        assert_eq!(status.code(), Some(0));
        assert!(seen.contains("pty-ready"), "{seen:?}");
    }
}
