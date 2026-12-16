use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use super::signal::Signal;

pub(crate) struct Exec<'a> {
    pub(crate) program: &'a Path,
    pub(crate) args: &'a [String],
    pub(crate) cwd: &'a Path,
    pub(crate) env: &'a BTreeMap<String, String>,
    pub(crate) input: Option<&'a [u8]>,
    pub(crate) signal: &'a Signal,
    pub(crate) timeout: Duration,
    pub(crate) max_buffer: usize,
    pub(crate) own_group: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ExecResult {
    pub(crate) code: i32,
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) error: Option<String>,
    pub(crate) timed_out: bool,
    pub(crate) max_buffer_exceeded: bool,
}

fn drain(mut source: impl Read + Send + 'static, cap: usize) -> std::thread::JoinHandle<(Vec<u8>, bool)> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut over = false;
        let mut chunk = [0u8; 65536];
        loop {
            match source.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out.len() + n > cap {
                        over = true;
                        let room = cap.saturating_sub(out.len());
                        out.extend_from_slice(&chunk[..room]);
                    } else {
                        out.extend_from_slice(&chunk[..n]);
                    }
                }
            }
        }
        (out, over)
    })
}

pub(crate) fn exec(request: &Exec<'_>) -> ExecResult {
    let mut command = crate::platform::command(request.program);
    command
        .args(request.args)
        .current_dir(request.cwd)
        .env_clear()
        .envs(request.env)
        .stdin(if request.input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if request.own_group {
        crate::platform::process_group(&mut command);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ExecResult { code: 1, error: Some(error.to_string()), ..ExecResult::default() };
        }
    };
    let pid = child.id();
    let stdout = drain(child.stdout.take().expect("piped stdout"), request.max_buffer);
    let stderr = drain(child.stderr.take().expect("piped stderr"), request.max_buffer);
    if let (Some(input), Some(mut stdin)) = (request.input, child.stdin.take()) {
        let input = input.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let started = Instant::now();
    let mut timed_out = false;
    let mut killed = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if !killed && (request.signal.aborted() || started.elapsed() >= request.timeout) {
            timed_out = !request.signal.aborted();
            killed = true;
            if request.own_group {
                let _ = crate::platform::kill_group(pid, crate::platform::SIGTERM);
            }
            let _ = child.kill();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (out, out_over) = stdout.join().unwrap_or_default();
    let (err, err_over) = stderr.join().unwrap_or_default();
    let exit_code = status.and_then(|status| status.code());
    let over = out_over || err_over;
    let failed = killed || over || exit_code != Some(0);
    if !failed {
        return ExecResult { code: 0, exit_code: Some(0), stdout: out, stderr: err, ..ExecResult::default() };
    }
    let code = exit_code.unwrap_or(1);
    let shown = format!("{} {}", request.program.display(), request.args.join(" "));
    let error = if timed_out {
        format!("Command timed out after {} milliseconds: {shown}", request.timeout.as_millis())
    } else if killed {
        format!("Command was killed with SIGTERM (Termination): {shown}")
    } else if over {
        format!("Command failed: {shown}\nmaxBuffer exceeded")
    } else {
        format!("Command failed with exit code {code}: {shown}")
    };
    ExecResult { code, exit_code, stdout: out, stderr: err, error: Some(error), timed_out, max_buffer_exceeded: over }
}

pub(crate) fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| *byte as char).collect()
}

pub(crate) fn latin1_bytes(text: &str) -> Vec<u8> {
    text.chars().map(|ch| ch as u32 as u8).collect()
}
