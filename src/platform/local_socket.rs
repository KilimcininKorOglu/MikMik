use std::cell::UnsafeCell;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, PeekNamedPipe, WaitNamedPipeW};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

const BUFFER: u32 = 65536;
const BUSY_WAIT_MS: u32 = 30_000;

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

struct Owned(HANDLE);

// SAFETY: a kernel handle may be used and closed from any thread.
unsafe impl Send for Owned {}
// SAFETY: as above; every call on it is thread-safe in the kernel.
unsafe impl Sync for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: the handle is owned here and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct Pending {
    overlapped: Box<UnsafeCell<OVERLAPPED>>,
    event: Owned,
}

// SAFETY: moving a Pending between threads leaves the kernel's pointer
// stable. Only one thread at a time owns or waits on the operation.
unsafe impl Send for Pending {}

impl Pending {
    fn new() -> io::Result<Pending> {
        // SAFETY: a manual-reset, unnamed event with default security.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(last_error());
        }
        // SAFETY: `OVERLAPPED` is plain data; all-zero is its initial state.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;
        Ok(Pending { overlapped: Box::new(UnsafeCell::new(overlapped)), event: Owned(event) })
    }

    fn ptr(&self) -> *mut OVERLAPPED {
        // Never make a Rust reference to the structure while Windows can write it.
        self.overlapped.get()
    }

    fn result(&self, handle: HANDLE) -> io::Result<u32> {
        loop {
            let mut done = 0;
            // SAFETY: the handle, OVERLAPPED and any borrowed buffer stay live
            // until a terminal status. Poll without relying on a working event:
            // even GetOverlappedResult(..., TRUE) can fail in its own wait.
            if unsafe { GetOverlappedResult(handle, self.ptr(), &mut done, 0) } != 0 {
                return Ok(done);
            }
            let error = last_error();
            if error.raw_os_error() != Some(ERROR_IO_INCOMPLETE as i32) {
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn cancel_and_drain(&self, handle: HANDLE) -> io::Result<u32> {
        // SAFETY: target just this operation. Cancellation is asynchronous
        // and can lose a race with completion, so always collect the result.
        unsafe { CancelIoEx(handle, self.ptr()) };
        self.result(handle)
    }

    fn wait(&self, handle: HANDLE, millis: u32) -> io::Result<Option<u32>> {
        // SAFETY: the event belongs to this operation and is live.
        match unsafe { WaitForSingleObject(self.event.0, millis) } {
            WAIT_OBJECT_0 => self.result(handle).map(Some),
            WAIT_TIMEOUT => Ok(None),
            _ => {
                let error = last_error();
                let _ = self.cancel_and_drain(handle);
                Err(error)
            }
        }
    }

    fn finish(&self, handle: HANDLE, started: bool, timeout: Option<Duration>) -> io::Result<u32> {
        if started {
            return self.result(handle);
        }
        let error = last_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(error);
        }
        let millis = timeout.map_or(INFINITE, |timeout| timeout.as_millis().clamp(1, (INFINITE - 1) as u128) as u32);
        match self.wait(handle, millis)? {
            Some(done) => Ok(done),
            None => self.cancel_and_drain(handle).map_err(|_| io::Error::from(io::ErrorKind::WouldBlock)),
        }
    }
}

struct Inner {
    handle: RwLock<Option<Owned>>,
    server: bool,
    shut: AtomicBool,
    nonblocking: AtomicBool,
    read_timeout: Mutex<Option<Duration>>,
    write_timeout: Mutex<Option<Duration>>,
}

pub(crate) struct UnixStream(Arc<Inner>);

fn closed(code: u32) -> bool {
    matches!(code, ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED | ERROR_OPERATION_ABORTED)
}

impl UnixStream {
    fn from_handle(handle: HANDLE, server: bool) -> UnixStream {
        UnixStream(Arc::new(Inner {
            handle: RwLock::new(Some(Owned(handle))),
            server,
            shut: AtomicBool::new(false),
            nonblocking: AtomicBool::new(false),
            read_timeout: Mutex::new(None),
            write_timeout: Mutex::new(None),
        }))
    }

    pub(crate) fn connect<P: AsRef<Path>>(path: P) -> io::Result<UnixStream> {
        if !is_pipe_name(path.as_ref()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not a named pipe path", path.as_ref().display())));
        }
        let name = wide(path.as_ref());
        loop {
            // SAFETY: `name` is NUL-terminated and outlives the call.
            let handle = unsafe { CreateFileW(name.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_OVERLAPPED, std::ptr::null_mut()) };
            if handle != INVALID_HANDLE_VALUE {
                return Ok(UnixStream::from_handle(handle, false));
            }
            let error = last_error();
            if error.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
                return Err(error);
            }
            // SAFETY: as above.
            if unsafe { WaitNamedPipeW(name.as_ptr(), BUSY_WAIT_MS) } == 0 {
                return Err(last_error());
            }
        }
    }

    pub(crate) fn pair() -> io::Result<(UnixStream, UnixStream)> {
        let mut nonce = [0u8; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce).map_err(|_| io::Error::other("no randomness"))?;
        let hex: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let name = format!(r"\\.\pipe\claude-pair-{}-{hex}", std::process::id());
        let listener = UnixListener::bind(&name)?;
        let client = UnixStream::connect(&name)?;
        let (server, ()) = listener.accept()?;
        Ok((client, server))
    }

    pub(crate) fn try_clone(&self) -> io::Result<UnixStream> {
        Ok(UnixStream(self.0.clone()))
    }

    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        if timeout == Some(Duration::ZERO) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "cannot set a 0 duration timeout"));
        }
        *self.0.read_timeout.lock() = timeout;
        Ok(())
    }

    pub(crate) fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        if timeout == Some(Duration::ZERO) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "cannot set a 0 duration timeout"));
        }
        *self.0.write_timeout.lock() = timeout;
        Ok(())
    }

    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.0.nonblocking.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn shutdown(&self, _how: Shutdown) -> io::Result<()> {
        if self.0.shut.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        loop {
            if let Some(raw) = self.0.handle.read().as_ref().map(|owned| owned.0) {
                // SAFETY: cancels every operation on the live handle.
                unsafe { CancelIoEx(raw, std::ptr::null()) };
            }
            if let Some(mut guard) = self.0.handle.try_write_for(Duration::from_millis(10)) {
                if let Some(owned) = guard.take() {
                    if self.0.server {
                        // SAFETY: a server instance, still open.
                        unsafe { DisconnectNamedPipe(owned.0) };
                    }
                }
                return Ok(());
            }
        }
    }

    pub(crate) fn client_pid(&self) -> Option<u32> {
        let guard = self.0.handle.read();
        let owned = guard.as_ref()?;
        let mut pid = 0u32;
        // SAFETY: a live pipe handle and a valid out pointer.
        (self.0.server && unsafe { GetNamedPipeClientProcessId(owned.0, &mut pid) } != 0).then_some(pid)
    }

    fn read_bytes(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let guard = self.0.handle.read();
        let Some(handle) = guard.as_ref().map(|owned| owned.0) else { return Ok(0) };
        if self.0.shut.load(Ordering::SeqCst) {
            return Ok(0);
        }
        if self.0.nonblocking.load(Ordering::Relaxed) {
            let mut available = 0u32;
            // SAFETY: a live pipe handle and a valid out pointer.
            if unsafe { PeekNamedPipe(handle, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut available, std::ptr::null_mut()) } == 0 {
                // SAFETY: reads this thread's last error.
                let code = unsafe { GetLastError() };
                return if closed(code) { Ok(0) } else { Err(io::Error::from_raw_os_error(code as i32)) };
            }
            if available == 0 {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
        }
        let pending = Pending::new()?;
        // Lock before submission: contention can overwrite GetLastError.
        let timeout = *self.0.read_timeout.lock();
        let length = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: `buf` and the `OVERLAPPED` outlive the operation, which
        // `finish` waits out (or cancels and waits out).
        let started = unsafe { ReadFile(handle, buf.as_mut_ptr(), length, std::ptr::null_mut(), pending.ptr()) } != 0;
        match pending.finish(handle, started, timeout) {
            Ok(read) => Ok(read as usize),
            Err(error) if error.raw_os_error().is_some_and(|code| closed(code as u32)) => Ok(0),
            Err(error) => Err(error),
        }
    }

    fn write_bytes(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let guard = self.0.handle.read();
        let handle = match guard.as_ref() {
            Some(owned) if !self.0.shut.load(Ordering::SeqCst) => owned.0,
            _ => return Err(io::Error::from(io::ErrorKind::BrokenPipe)),
        };
        let pending = Pending::new()?;
        let timeout = *self.0.write_timeout.lock();
        let length = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: as in `read_bytes`.
        let started = unsafe { WriteFile(handle, buf.as_ptr(), length, std::ptr::null_mut(), pending.ptr()) } != 0;
        match pending.finish(handle, started, timeout) {
            Ok(written) => Ok(written as usize),
            Err(error) if error.raw_os_error().is_some_and(|code| closed(code as u32)) => Err(io::Error::from(io::ErrorKind::BrokenPipe)),
            Err(error) => Err(error),
        }
    }
}

impl Read for UnixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_bytes(buf)
    }
}

impl Read for &UnixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_bytes(buf)
    }
}

impl Write for UnixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_bytes(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for &UnixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_bytes(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct UnixListener {
    name: Vec<u16>,
    waiting: Mutex<Owned>,
    pending: Mutex<Option<Pending>>,
    nonblocking: AtomicBool,
}

fn instance(name: &[u16], first: bool) -> io::Result<Owned> {
    let flags = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    // SAFETY: `name` is NUL-terminated and outlives the call.
    let handle = unsafe { CreateNamedPipeW(name.as_ptr(), flags, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES, BUFFER, BUFFER, 0, std::ptr::null()) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(last_error());
    }
    Ok(Owned(handle))
}

impl UnixListener {
    pub(crate) fn bind<P: AsRef<Path>>(path: P) -> io::Result<UnixListener> {
        let name = wide(path.as_ref());
        let waiting = instance(&name, true)?;
        Ok(UnixListener { name, waiting: Mutex::new(waiting), pending: Mutex::new(None), nonblocking: AtomicBool::new(false) })
    }

    pub(crate) fn accept(&self) -> io::Result<(UnixStream, ())> {
        let mut waiting = self.waiting.lock();
        let mut slot = self.pending.lock();
        let handle = waiting.0;
        let pending = match slot.take() {
            Some(pending) => pending,
            None => {
                let pending = Pending::new()?;
                // SAFETY: a live server instance; the `OVERLAPPED` is kept
                // in `self.pending` until the connect completes.
                if unsafe { ConnectNamedPipe(handle, pending.ptr()) } != 0 {
                    return self.hand_over(&mut waiting);
                }
                // SAFETY: reads this thread's last error.
                let code = unsafe { GetLastError() };
                if code == ERROR_PIPE_CONNECTED {
                    return self.hand_over(&mut waiting);
                }
                if code != ERROR_IO_PENDING {
                    return Err(io::Error::from_raw_os_error(code as i32));
                }
                pending
            }
        };
        let millis = if self.nonblocking.load(Ordering::Relaxed) { 0 } else { INFINITE };
        match pending.wait(handle, millis) {
            Ok(None) => {
                *slot = Some(pending);
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            }
            Err(error) if error.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) => {
                // A client that came and went: start over on a new instance.
                *waiting = instance(&self.name, false)?;
                Err(error)
            }
            _ => self.hand_over(&mut waiting),
        }
    }

    fn hand_over(&self, waiting: &mut Owned) -> io::Result<(UnixStream, ())> {
        let next = instance(&self.name, false)?;
        let connected = std::mem::replace(waiting, next);
        let handle = connected.0;
        std::mem::forget(connected);
        Ok((UnixStream::from_handle(handle, true), ()))
    }

    pub(crate) fn incoming(&self) -> impl Iterator<Item = io::Result<UnixStream>> + '_ {
        std::iter::from_fn(move || Some(self.accept().map(|(stream, ())| stream)))
    }

    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.nonblocking.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for UnixListener {
    fn drop(&mut self) {
        let waiting = self.waiting.get_mut().0;
        if let Some(pending) = self.pending.get_mut().take() {
            let _ = pending.cancel_and_drain(waiting);
        }
    }
}

pub(crate) type AsyncStream = tokio::net::windows::named_pipe::NamedPipeServer;

pub(crate) struct AsyncListener {
    name: std::ffi::OsString,
    waiting: tokio::sync::Mutex<AsyncStream>,
}

fn async_instance(name: &std::ffi::OsStr, first: bool) -> io::Result<AsyncStream> {
    tokio::net::windows::named_pipe::ServerOptions::new()
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .pipe_mode(tokio::net::windows::named_pipe::PipeMode::Byte)
        .in_buffer_size(BUFFER)
        .out_buffer_size(BUFFER)
        .create(name)
}

impl AsyncListener {
    pub(crate) fn bind(path: &Path) -> io::Result<AsyncListener> {
        let name = path.as_os_str().to_os_string();
        let waiting = async_instance(&name, true)?;
        Ok(AsyncListener { name, waiting: tokio::sync::Mutex::new(waiting) })
    }

    pub(crate) async fn accept(&self) -> io::Result<(AsyncStream, ())> {
        let mut waiting = self.waiting.lock().await;
        waiting.connect().await?;
        let next = async_instance(&self.name, false)?;
        Ok((std::mem::replace(&mut *waiting, next), ()))
    }
}

pub(crate) fn async_client_pid(stream: &AsyncStream) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    let mut pid = 0u32;
    // SAFETY: a live server instance's handle and a valid out pointer.
    (unsafe { GetNamedPipeClientProcessId(stream.as_raw_handle() as HANDLE, &mut pid) } != 0 && pid > 0).then_some(pid)
}

pub(crate) fn pipe_name(path: &str) -> Option<String> {
    let separator = |byte: u8| byte == b'\\' || byte == b'/';
    let bytes = path.as_bytes();
    if bytes.len() < 9 || !separator(bytes[0]) || !separator(bytes[1]) || !matches!(bytes[2], b'.' | b'?') || !separator(bytes[3]) {
        return None;
    }
    if !bytes[4..8].eq_ignore_ascii_case(b"pipe") || !separator(bytes[8]) {
        return None;
    }
    let rest = &path[9..];
    let (local, name) = match rest.as_bytes() {
        [l, o, c, a, al, sep, ..] if [*l, *o, *c, *a, *al].eq_ignore_ascii_case(b"LOCAL") && separator(*sep) => (true, &rest[6..]),
        _ => (false, rest),
    };
    let usable = !name.is_empty()
        && !name.bytes().any(separator)
        && name != "."
        && name != ".."
        && !name.ends_with(['.', ' '])
        && !(path.starts_with(r"\\?\") && path.contains('/'));
    usable.then(|| if local { format!("LOCAL\\{name}") } else { name.to_string() })
}

pub(crate) fn is_pipe_name(path: &Path) -> bool {
    pipe_name(&path.to_string_lossy()).is_some()
}

pub(crate) fn pipe_exists(path: &Path) -> bool {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    if !is_pipe_name(path) {
        return false;
    }
    let name = wide(path);
    // SAFETY: `name` is NUL-terminated and outlives the call; 1 ms is
    // `NMPWAIT_NOWAIT`.
    if unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != 0 {
        return true;
    }
    // SAFETY: reads this thread's last error.
    let error = unsafe { GetLastError() };
    error != ERROR_FILE_NOT_FOUND
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_out_read_does_not_consume_the_next_byte() -> io::Result<()> {
        let (mut client, mut server) = UnixStream::pair()?;
        server.set_read_timeout(Some(Duration::from_millis(1)))?;
        let mut byte = [0];
        assert_eq!(server.read(&mut byte).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        client.write_all(b"x")?;
        server.set_read_timeout(Some(Duration::from_secs(1)))?;
        server.read_exact(&mut byte)?;
        assert_eq!(byte, *b"x");
        Ok(())
    }

    #[test]
    fn failed_wait_drains_connect_and_preserves_wait_error() -> io::Result<()> {
        use windows_sys::Win32::Foundation::{DuplicateHandle, ERROR_ACCESS_DENIED};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let name = format!(r"\\.\pipe\claude-wait-test-{}", std::process::id());
        let listener = UnixListener::bind(&name)?;
        listener.set_nonblocking(true)?;
        assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        let handle = listener.waiting.lock().0;
        let mut slot = listener.pending.lock();
        let pending = slot.as_mut().unwrap();

        // Wait through a duplicate without SYNCHRONIZE access. The kernel
        // still has the original, valid event in the OVERLAPPED.
        let mut restricted = std::ptr::null_mut();
        // SAFETY: both processes are ours, with a live event and valid out pointer.
        unsafe {
            let process = GetCurrentProcess();
            if DuplicateHandle(process, pending.event.0, process, &mut restricted, 0, 0, 0) == 0 {
                return Err(last_error());
            }
        }
        let original = std::mem::replace(&mut pending.event, Owned(restricted));
        let result = pending.wait(handle, 0);
        pending.event = original;
        let mut done = 0;
        // SAFETY: the listener retains the operation through this nonblocking
        // check and drains it on drop even if an assertion fails.
        let completed = unsafe { GetOverlappedResult(handle, pending.ptr(), &mut done, 0) };
        let status = last_error();
        assert_eq!(result.unwrap_err().raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        assert_eq!(completed, 0);
        assert_eq!(status.raw_os_error(), Some(ERROR_OPERATION_ABORTED as i32));
        Ok(())
    }

    #[test]
    fn pending_connect_survives_poll_and_is_drained_on_drop() -> io::Result<()> {
        let name = format!(r"\\.\pipe\claude-poll-test-{}", std::process::id());
        let listener = UnixListener::bind(&name)?;
        listener.set_nonblocking(true)?;
        assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        let mut client = UnixStream::connect(&name)?;
        listener.set_nonblocking(false)?;
        let (mut server, ()) = listener.accept()?;
        client.write_all(b"x")?;
        let mut byte = [0];
        server.read_exact(&mut byte)?;
        assert_eq!(byte, *b"x");
        drop((client, server));

        listener.set_nonblocking(true)?;
        assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        drop(listener);
        let _rebound = UnixListener::bind(&name)?;
        Ok(())
    }
}
