use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use super::engine::Answer;
use super::host::{self, Child, Piece};

const MOST_OPEN: usize = 256;
const NOT_HELD: &str = "takes a token this hooks module holds open";
const SIGNALS: [&str; 10] = ["SIGTERM", "SIGKILL", "SIGINT", "SIGHUP", "SIGQUIT", "SIGUSR1", "SIGUSR2", "SIGSTOP", "SIGCONT", "SIGWINCH"];

pub(super) struct Held {
    plugin: String,
    command: String,
    child: Child,
}

impl Held {
    fn said(&self, text: &str) -> String {
        format!("{}: $.process({}) {text}", self.plugin, self.command)
    }
}

#[derive(Default)]
pub(super) struct Tokens(HashMap<String, Held>);

fn mint() -> String {
    let mut bytes = [0u8; 24];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes);
    format!("tok_{}", bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>())
}

fn checked(op: &str, problem: Option<String>) -> Result<(), String> {
    problem.map_or(Ok(()), |problem| Err(format!("{op}: {problem} (host check)")))
}

fn send_problem(args: &Value) -> Option<String> {
    let text = args.get("text");
    let (sent, base64) = match args.get("base64") {
        Some(base64) => (base64, true),
        None => (text.unwrap_or(&Value::Null), false),
    };
    let (Some(_), Some(sent)) = (text.and_then(Value::as_str), sent.as_str()) else {
        return Some("takes { token, text } or { token, base64 }".into());
    };
    use base64::Engine;
    let bytes = if base64 { base64::engine::general_purpose::STANDARD.decode(sent).ok() } else { Some(sent.as_bytes().to_vec()) };
    let length = bytes.as_ref().map_or(sent.len() / 4 * 3, Vec::len);
    if length > host::LIMIT {
        return Some(format!("takes up to {} bytes", host::LIMIT));
    }
    match bytes {
        Some(bytes) if !base64 || base64::engine::general_purpose::STANDARD.encode(&bytes) == sent => None,
        _ => Some("takes bytes as { base64 }".into()),
    }
}

impl Tokens {
    pub(super) fn open(&mut self, plugin: &str, cwd: &Path, session_id: &str, args: &Value) -> Answer {
        if self.0.values().filter(|held| held.plugin == plugin).count() >= MOST_OPEN {
            return Err(format!("$.process: refused: a hooks module holds at most {MOST_OPEN} open"));
        }
        let child = host::open(plugin, cwd, session_id, args)?;
        let command = args["argv"][0].as_str().unwrap_or_default().to_string();
        let token = mint();
        let mut made = Map::new();
        if let Some(pid) = child.pid() {
            made.insert("pid".into(), json!(pid));
        }
        made.insert("token".into(), json!(token));
        self.0.insert(token, Held { plugin: plugin.to_string(), command, child });
        Ok(Some(Value::Object(made)))
    }

    fn held(&self, plugin: &str, op: &str, args: &Value) -> Result<&Held, String> {
        args.get("token").and_then(Value::as_str).and_then(|token| self.0.get(token)).filter(|held| held.plugin == plugin)
            .ok_or_else(|| format!("{plugin}: {op}: {NOT_HELD}"))
    }

    pub(super) fn end(&self, plugin: &str, args: &Value) -> Answer {
        let held = self.held(plugin, "process.end", args)?;
        if !held.child.has_ended() {
            held.child.stdin().lock().unwrap_or_else(|error| error.into_inner()).take();
        }
        Ok(None)
    }

    pub(super) fn signal(&self, plugin: &str, args: &Value) -> Answer {
        let signal = args.get("signal").and_then(Value::as_str).filter(|signal| SIGNALS.contains(signal));
        let to = args.get("to").and_then(Value::as_str).filter(|to| matches!(*to, "child" | "group"));
        let problem = match (signal, to) {
            (None, _) => Some(format!("signal is one of {}", SIGNALS.join(", "))),
            (_, None) => Some("to is 'child' or 'group'".into()),
            _ => None,
        };
        checked("process.signal", problem)?;
        let held = self.held(plugin, "process.signal", args)?;
        let (Some(signal), Some(to), Some(pid)) = (signal, to, held.child.pid().filter(|_| !held.child.has_ended())) else {
            return Err(held.said("has exited"));
        };
        #[cfg(unix)]
        {
            let number = match signal {
                "SIGTERM" => libc::SIGTERM,
                "SIGKILL" => libc::SIGKILL,
                "SIGINT" => libc::SIGINT,
                "SIGHUP" => libc::SIGHUP,
                "SIGQUIT" => libc::SIGQUIT,
                "SIGUSR1" => libc::SIGUSR1,
                "SIGUSR2" => libc::SIGUSR2,
                "SIGSTOP" => libc::SIGSTOP,
                "SIGCONT" => libc::SIGCONT,
                _ => libc::SIGWINCH,
            };
            let pid = i32::try_from(pid).map_err(|_| held.said("has exited"))?;
            let target = if to == "group" { -pid } else { pid };
            // SAFETY: a plain signal to the child this token holds, or its group.
            if unsafe { libc::kill(target, number) } != 0 {
                return Err(held.said("has exited"));
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (signal, to, pid);
        }
        Ok(None)
    }

    pub(super) fn close(&mut self, plugin: &str, args: &Value) -> Answer {
        self.held(plugin, "process.close", args)?;
        if let Some(token) = args.get("token").and_then(Value::as_str) {
            self.0.remove(token);
        }
        Ok(None)
    }

    pub(super) fn sender(&self, plugin: &str, args: &Value) -> Result<Sending, String> {
        checked("process.send", send_problem(args))?;
        let held = self.held(plugin, "process.send", args)?;
        let bytes = match args.get("base64").and_then(Value::as_str) {
            Some(base64) => {
                use base64::Engine;
                let bytes = base64::engine::general_purpose::STANDARD.decode(base64).unwrap_or_default();
                if args.get("text").and_then(Value::as_str).is_some_and(|text| !text.is_empty() && text.as_bytes() != bytes.as_slice()) {
                    return Err(held.said("refused a send: text is no longer what base64 reads as; a hook passes text alone, or both"));
                }
                bytes
            }
            None => args.get("text").and_then(Value::as_str).unwrap_or_default().as_bytes().to_vec(),
        };
        if held.child.has_ended() || held.child.pid().is_none() {
            return Err(held.said("has exited"));
        }
        Ok(Sending { stdin: held.child.stdin(), bytes, said: [held.said("takes no more input"), held.said("closed its input")] })
    }

    pub(super) fn reader(&self, plugin: &str, args: &Value) -> Result<Reading, String> {
        let bytes = match args.get("as").and_then(Value::as_str) {
            Some("text") => false,
            Some("bytes") => true,
            _ => return Err("process.read: as is 'text' or 'bytes' (host check)".into()),
        };
        self.held(plugin, "process.read", args)?;
        let token = args["token"].as_str().unwrap_or_default().to_string();
        Ok(Reading { pieces: self.0[&token].child.pieces(), bytes, token })
    }

    pub(super) fn release(&mut self, token: &str) {
        self.0.remove(token);
    }
}

pub(super) struct Sending {
    stdin: Arc<Mutex<Option<std::process::ChildStdin>>>,
    bytes: Vec<u8>,
    said: [String; 2],
}

impl Sending {
    pub(super) fn send(self) -> Answer {
        let mut stdin = self.stdin.lock().unwrap_or_else(|error| error.into_inner());
        let Some(pipe) = stdin.as_mut() else {
            let [closed, _] = self.said;
            return Err(closed);
        };
        match pipe.write_all(&self.bytes).and_then(|()| pipe.flush()) {
            Ok(()) => Ok(None),
            Err(_) => {
                let [_, failed] = self.said;
                Err(failed)
            }
        }
    }
}

pub(super) struct Reading {
    pieces: Arc<Mutex<std::sync::mpsc::Receiver<Piece>>>,
    bytes: bool,
    pub(super) token: String,
}

impl Reading {
    pub(super) fn read(&self) -> (Answer, bool) {
        let pieces = self.pieces.lock().unwrap_or_else(|error| error.into_inner());
        match pieces.recv() {
            Ok(Piece::Chunk(chunk)) => {
                let stream = chunk.get("stream").cloned().unwrap_or(Value::Null);
                if !self.bytes {
                    return (Ok(Some(json!({ "stream": stream, "text": chunk.get("text").cloned().unwrap_or(Value::Null) }))), false);
                }
                use base64::Engine;
                let base64 = match chunk.get("base64").and_then(Value::as_str) {
                    Some(base64) => base64.to_string(),
                    None => base64::engine::general_purpose::STANDARD.encode(chunk.get("text").and_then(Value::as_str).unwrap_or_default()),
                };
                (Ok(Some(json!({ "stream": stream, "base64": base64 }))), false)
            }
            Ok(Piece::Ended(ended)) => (Ok(Some(json!({ "exit": ended }))), true),
            Ok(Piece::Failed(reason)) => (Err(reason), true),
            Err(_) => (Ok(Some(json!({ "exit": { "code": null, "signal": "SIGKILL" } }))), true),
        }
    }
}
