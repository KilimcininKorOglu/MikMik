use std::io;

#[cfg(unix)]
pub(crate) fn kill_tree(pid: u32, signal: i32) -> io::Result<()> {
    let pid = pid as i32;
    match super::kill(-pid, signal) {
        Ok(()) => Ok(()),
        Err(group) => super::kill(pid, signal).map_err(|_| group),
    }
}

// The kernel closes the last job handle even when the CLI exits without
// unwinding. A normally completed command can release detached descendants.
#[cfg(windows)]
pub(crate) struct ShellJob {
    handle: std::os::windows::io::OwnedHandle,
    // Some SSH hosts disallow nested jobs. Pin the PID with a process
    // handle so cancellation still targets this tree, not a reused PID.
    action: OnDrop,
}

#[cfg(windows)]
enum OnDrop {
    TerminateJob,
    KillTree(u32),
    Release,
}

#[cfg(windows)]
impl Drop for ShellJob {
    fn drop(&mut self) {
        match self.action {
            OnDrop::TerminateJob => {
                use std::os::windows::io::AsRawHandle;
                use windows_sys::Win32::System::JobObjects::TerminateJobObject;
                // KILL_ON_JOB_CLOSE also covers abrupt CLI exit, but can
                // report exit code zero for an explicitly stopped command.
                // SAFETY: the job handle is live until after this drop.
                unsafe { TerminateJobObject(self.handle.as_raw_handle(), 1) };
            }
            OnDrop::KillTree(pid) => { let _ = kill_tree(pid, super::SIGKILL); }
            OnDrop::Release => {}
        }
    }
}

#[cfg(windows)]
impl ShellJob {
    fn kill_on_close(&self, enabled: bool) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        if enabled {
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        // SAFETY: the handle is live and the size matches the information class.
        unsafe {
            SetInformationJobObject(self.handle.as_raw_handle(), JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(), std::mem::size_of_val(&limits) as u32) != 0
        }
    }

    // Assigning a running shell can miss its first child. In particular,
    // Git for Windows' launcher immediately starts the real bash.exe.
    pub(crate) fn spawn(command: &mut tokio::process::Command) -> io::Result<(tokio::process::Child, Self)> {
        use std::os::windows::io::BorrowedHandle;
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtResumeProcess(process: std::os::windows::io::RawHandle) -> i32;
        }
        let mut child = command.kill_on_drop(false).creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW).spawn()?;
        let process = child.raw_handle().expect("newly spawned shell has a handle");
        let job = if let Some(job) = Self::attach(process) {
            job
        } else {
            // SAFETY: child owns this process handle throughout the duplicate.
            let handle = match unsafe { BorrowedHandle::borrow_raw(process) }.try_clone_to_owned() {
                Ok(handle) => handle,
                Err(error) => {
                    let _ = child.start_kill();
                    return Err(error);
                }
            };
            Self { handle, action: OnDrop::KillTree(child.id().expect("newly spawned shell has a PID")) }
        };
        // SAFETY: the child owns the live process handle, opened by
        // CreateProcess with resume rights. std has closed the thread handle.
        let status = unsafe { NtResumeProcess(process) };
        if status < 0 {
            let _ = child.start_kill();
            return Err(io::Error::other(format!("NtResumeProcess: {status:#x}")));
        }
        Ok((child, job))
    }

    fn attach(process: std::os::windows::io::RawHandle) -> Option<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
        // SAFETY: unnamed, non-inheritable job. Take ownership of the newly
        // created handle only on success; child owns its process handle.
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return None;
            }
            let job = Self { handle: OwnedHandle::from_raw_handle(handle), action: OnDrop::TerminateJob };
            (job.kill_on_close(true) && AssignProcessToJobObject(job.handle.as_raw_handle(), process) != 0)
                .then_some(job)
        }
    }

    pub(crate) fn release(mut self) {
        if matches!(self.action, OnDrop::TerminateJob) {
            self.kill_on_close(false);
        }
        self.action = OnDrop::Release;
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_job_closes_the_shell_and_its_first_child() {
    use std::process::Stdio;
    use tokio::io::AsyncBufReadExt;
    use tokio::time::{timeout, Duration};
    let mut command = tokio::process::Command::new(std::path::Path::new(&super::shell::system_root()).join(r"System32\cmd.exe"));
    command.raw_arg(r#"/d /c cmd /d /c "echo ready & set /p hold=""#)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true);
    let (mut child, job) = ShellJob::spawn(&mut command).unwrap();
    let _input = child.stdin.take().unwrap();
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    timeout(Duration::from_secs(5), async {
        assert_eq!(lines.next_line().await.unwrap().unwrap().trim(), "ready");
        drop(job);
        assert!(lines.next_line().await.unwrap().is_none());
        assert!(!child.wait().await.unwrap().success());
    }).await.unwrap();
}

#[cfg(any(windows, test))]
fn wait_for_tree_helper(mut helper: std::process::Child, timeout: std::time::Duration) -> io::Result<std::process::ExitStatus> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = helper.try_wait()? {
            return Ok(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = helper.kill();
            #[cfg(unix)]
            let _ = helper.wait();
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn windows_tree_helper_timeout_does_not_wait_for_inherited_input() {
    #[cfg(windows)]
    let mut command = std::process::Command::new("cmd.exe");
    #[cfg(windows)]
    command.args(["/d", "/c", "set /p hold="]);
    #[cfg(unix)]
    let mut command = std::process::Command::new("cat");
    let child = command.stdin(std::process::Stdio::piped())
        .spawn().unwrap();
    assert_eq!(wait_for_tree_helper(child, std::time::Duration::ZERO).unwrap_err().kind(), io::ErrorKind::TimedOut);
}

#[cfg(windows)]
pub(crate) fn kill_tree(pid: u32, _signal: i32) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let taskkill = std::path::Path::new(&super::shell::system_root()).join("System32").join("taskkill.exe");
    let status = crate::runtime_env::command(&taskkill)
        .current_dir(taskkill.parent().unwrap())
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .and_then(|helper| wait_for_tree_helper(helper, std::time::Duration::from_secs(2)));
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => super::kill(pid as i32, super::SIGKILL),
        Err(error) => {
            crate::skills::debug_log_line(&format!("killProcessTree taskkill failed: {}", crate::node_path::error_code(&error)));
            super::kill(pid as i32, super::SIGKILL)
        }
    }
}
