use std::sync::mpsc;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use base64::Engine;
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::{CREDENTIALS_ITEM, Cache, STATE, StrictRead, now_ms, service_for};

pub(crate) const CHUNK: usize = 2400;
pub(crate) const MAX_CHUNKS: usize = 256;
const CALL_TIMEOUT_MS: u64 = 2000;
const PROBE_TIMEOUT_MS: u64 = 10_000;
const CACHE_TTL_MS: i64 = 30_000;
pub(crate) const ACCOUNT: &str = "claude-code-user";

pub(crate) trait Secrets: Send + Sync {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, String>;
    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), String>;
    fn delete(&self, service: &str, name: &str) -> Result<bool, String>;
}

#[derive(Default)]
pub(crate) struct MemorySecrets {
    entries: Mutex<std::collections::BTreeMap<String, String>>,
}

impl MemorySecrets {
    fn target(service: &str, name: &str) -> String {
        format!("{service}/{name}")
    }
}

impl Secrets for MemorySecrets {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, String> {
        Ok(self.entries.lock().get(&Self::target(service, name)).cloned())
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), String> {
        if value.is_empty() {
            self.entries.lock().remove(&Self::target(service, name));
        } else {
            self.entries.lock().insert(Self::target(service, name), value.to_string());
        }
        Ok(())
    }

    fn delete(&self, service: &str, name: &str) -> Result<bool, String> {
        Ok(self.entries.lock().remove(&Self::target(service, name)).is_some())
    }
}

#[cfg(all(windows, not(test)))]
struct WinCred;

#[cfg(all(windows, not(test)))]
mod wincred {
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{CRED_PERSIST_ENTERPRISE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn message(code: u32) -> String {
        let text = std::io::Error::from_raw_os_error(code as i32).to_string();
        let suffix = format!(" (os error {code})");
        text.strip_suffix(&suffix).unwrap_or(&text).trim_end().to_string()
    }

    impl super::Secrets for super::WinCred {
        fn get(&self, service: &str, name: &str) -> Result<Option<String>, String> {
            let target = wide(&format!("{service}/{name}"));
            let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
            // SAFETY: `target` is NUL-terminated and outlives the call; on
            // success `credential` points to a buffer the system allocated.
            if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
                // SAFETY: reads this thread's last error.
                let code = unsafe { GetLastError() };
                return if code == ERROR_NOT_FOUND { Ok(None) } else { Err(message(code)) };
            }
            // SAFETY: the system filled `credential`; its blob is
            // `CredentialBlobSize` bytes and lives until `CredFree`.
            let bytes = unsafe {
                let found = &*credential;
                let bytes = if found.CredentialBlob.is_null() || found.CredentialBlobSize == 0 { Vec::new() } else { std::slice::from_raw_parts(found.CredentialBlob, found.CredentialBlobSize as usize).to_vec() };
                CredFree(credential as *const _);
                bytes
            };
            Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
        }

        fn set(&self, service: &str, name: &str, value: &str) -> Result<(), String> {
            if value.is_empty() {
                return self.delete(service, name).map(|_| ());
            }
            let mut target = wide(&format!("{service}/{name}"));
            let mut user = wide(name);
            let mut blob = value.as_bytes().to_vec();
            let credential = CREDENTIALW {
                Type: CRED_TYPE_GENERIC,
                TargetName: target.as_mut_ptr(),
                UserName: user.as_mut_ptr(),
                CredentialBlobSize: blob.len() as u32,
                CredentialBlob: blob.as_mut_ptr(),
                Persist: CRED_PERSIST_ENTERPRISE,
                ..Default::default()
            };
            // SAFETY: every pointer in `credential` names a live buffer above.
            let written = unsafe { CredWriteW(&credential, 0) } != 0;
            blob.iter_mut().for_each(|byte| *byte = 0);
            if written {
                Ok(())
            } else {
                // SAFETY: reads this thread's last error.
                Err(message(unsafe { GetLastError() }))
            }
        }

        fn delete(&self, service: &str, name: &str) -> Result<bool, String> {
            let target = wide(&format!("{service}/{name}"));
            // SAFETY: `target` is NUL-terminated and outlives the call.
            if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
                return Ok(true);
            }
            // SAFETY: reads this thread's last error.
            let code = unsafe { GetLastError() };
            if code == ERROR_NOT_FOUND { Ok(false) } else { Err(message(code)) }
        }
    }
}

fn default_backend() -> Arc<dyn Secrets> {
    #[cfg(all(windows, not(test)))]
    {
        Arc::new(WinCred)
    }
    #[cfg(not(all(windows, not(test))))]
    {
        Arc::new(MemorySecrets::default())
    }
}

static BACKEND: LazyLock<Mutex<Arc<dyn Secrets>>> = LazyLock::new(|| Mutex::new(default_backend()));

static QUEUE: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn use_backend(store: Arc<dyn Secrets>) {
    *BACKEND.lock() = store;
    STATE.lock().credman_probe = None;
}

fn call<T: Send + 'static>(what: &'static str, timeout_ms: u64, op: impl FnOnce(&dyn Secrets) -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let _turn = QUEUE.lock();
    let backend = BACKEND.lock().clone();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(op(&*backend));
    });
    receiver.recv_timeout(Duration::from_millis(timeout_ms)).unwrap_or_else(|_| Err(format!("{what} timed out after {timeout_ms}ms")))
}

fn get(service: &str, name: &str) -> Result<Option<String>, String> {
    let (service, name) = (service.to_string(), name.to_string());
    call("Bun.secrets.get", CALL_TIMEOUT_MS, move |store| store.get(&service, &name))
}

fn set(service: &str, name: &str, value: &str) -> Result<(), String> {
    let (service, name, value) = (service.to_string(), name.to_string(), value.to_string());
    call("Bun.secrets.set", CALL_TIMEOUT_MS, move |store| store.set(&service, &name, &value))
}

fn delete_one(service: &str, name: &str) -> Result<bool, String> {
    let (service, name) = (service.to_string(), name.to_string());
    call("Bun.secrets.delete", CALL_TIMEOUT_MS, move |store| store.delete(&service, &name))
}

struct Key {
    service: String,
    name: String,
}

impl Key {
    fn record() -> Key {
        Key { service: service_for(CREDENTIALS_ITEM), name: ACCOUNT.to_string() }
    }

    fn part(&self, part: impl std::fmt::Display) -> String {
        format!("{}#{part}", self.name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Meta {
    n: usize,
    l: usize,
}

fn meta_of(value: &Value) -> Option<Meta> {
    let n = value.get("n")?.as_u64()? as usize;
    let l = value.get("l")?.as_u64()? as usize;
    (n > 0 && n <= MAX_CHUNKS && l > 0 && l <= n * CHUNK).then_some(Meta { n, l })
}

fn read_meta(key: &Key) -> Result<Option<Meta>, String> {
    let Some(text) = get(&key.service, &key.part("m"))? else { return Ok(None) };
    Ok(serde_json::from_str::<Value>(&text).ok().as_ref().and_then(meta_of))
}

fn read_text(key: &Key) -> Result<Option<String>, String> {
    let Some(meta) = read_meta(key)? else { return get(&key.service, &key.name) };
    let mut parts = Vec::with_capacity(meta.n);
    for index in 0..meta.n {
        parts.push(get(&key.service, &key.part(index))?);
    }
    let joined: String = parts.iter().map(|part| part.as_deref().unwrap_or("")).collect();
    if joined.len() != meta.l || parts.iter().any(Option::is_none) {
        return Err(format!("chunked read inconsistent: got {}B of {}B across {} chunks", joined.len(), meta.l, meta.n));
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(joined.as_bytes()).map_err(|error| error.to_string())?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

#[derive(Debug)]
struct Oversize(String);

fn write_text(key: &Key, text: &str) -> Result<(), Result<Oversize, String>> {
    let before = read_meta(key).map_err(Err)?;
    let size = text.len();
    if size <= CHUNK {
        set(&key.service, &key.name, text).map_err(Err)?;
        if let Some(before) = before {
            set(&key.service, &key.part("p"), &before.n.to_string()).map_err(Err)?;
            delete_one(&key.service, &key.part("m")).map_err(Err)?;
            for index in 0..before.n {
                let _ = delete_one(&key.service, &key.part(index));
            }
            let _ = delete_one(&key.service, &key.part("p"));
        }
        return Ok(());
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let count = encoded.len().div_ceil(CHUNK);
    if count > MAX_CHUNKS {
        return Err(Ok(Oversize(format!("SecureStorageData too large for Credential Manager ({size}B; max ~{}B)", MAX_CHUNKS * CHUNK * 3 / 4))));
    }
    let previous = before.map_or(0, |before| before.n);
    set(&key.service, &key.part("p"), &previous.max(count).to_string()).map_err(Err)?;
    for (index, chunk) in encoded.as_bytes().chunks(CHUNK).enumerate() {
        set(&key.service, &key.part(index), std::str::from_utf8(chunk).unwrap_or_default()).map_err(Err)?;
    }
    set(&key.service, &key.part("m"), &json!({"n": count, "l": encoded.len()}).to_string()).map_err(Err)?;
    let _ = delete_one(&key.service, &key.name);
    for index in count..previous {
        let _ = delete_one(&key.service, &key.part(index));
    }
    let _ = delete_one(&key.service, &key.part("p"));
    Ok(())
}

fn remove_all(key: &Key) -> Result<(), String> {
    let meta = read_meta(key)?;
    let mut first_error = delete_one(&key.service, &key.name).err();
    if let Some(meta) = meta {
        for index in 0..meta.n {
            if let Err(error) = delete_one(&key.service, &key.part(index)) {
                first_error.get_or_insert(error);
            }
        }
        if let Err(error) = delete_one(&key.service, &key.part("m")) {
            first_error.get_or_insert(error);
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    let pending = get(&key.service, &key.part("p")).ok().flatten().map_or(0, |text| parse_int(&text).clamp(0, MAX_CHUNKS as i64) as usize);
    let known = meta.map_or(0, |meta| meta.n);
    let mut end = known.max(pending);
    while end < MAX_CHUNKS && matches!(get(&key.service, &key.part(end)), Ok(Some(_))) {
        end += 1;
    }
    let _ = delete_one(&key.service, &key.part("m"));
    let _ = delete_one(&key.service, &key.part("p"));
    for index in known..end {
        let _ = delete_one(&key.service, &key.part(index));
    }
    Ok(())
}

fn parse_int(text: &str) -> i64 {
    let text = text.trim_start();
    let (sign, digits) = match text.as_bytes().first() {
        Some(b'-') => (-1, &text[1..]),
        Some(b'+') => (1, &text[1..]),
        _ => (1, text),
    };
    let end = digits.bytes().position(|byte| !byte.is_ascii_digit()).unwrap_or(digits.len());
    digits[..end].parse::<i64>().map_or(0, |value| sign * value)
}

fn parse(text: &str) -> Result<Option<Value>, ()> {
    serde_json::from_str::<Value>(text).map(|value| (!value.is_null()).then_some(value)).map_err(|_| ())
}

fn warn(message: &str) {
    crate::skills::debug_log_at("WARN", message);
}

fn available() -> bool {
    if let Some(answered) = STATE.lock().credman_probe {
        return answered;
    }
    let generation = STATE.lock().generation;
    let key = Key::record();
    let started = now_ms();
    let left = || PROBE_TIMEOUT_MS.saturating_sub((now_ms() - started).max(0) as u64).max(1);
    let probe = |name: String| {
        let service = key.service.clone();
        call("probe", left(), move |store| store.get(&service, &name))
    };
    let answered = match probe(key.name.clone()) {
        Err(_) => false,
        Ok(found) => {
            // `None`: the chunks do not add up, so nothing is primed.
            let found = match found {
                Some(text) => Some(Some(text)),
                None => (|| {
                    let Some(meta) = probe(key.part("m")).ok().flatten() else { return Some(None) };
                    let meta = meta_of(&serde_json::from_str::<Value>(&meta).ok()?)?;
                    let mut parts = Vec::with_capacity(meta.n);
                    for index in 0..meta.n {
                        parts.push(probe(key.part(index)).ok()?);
                    }
                    let joined: String = parts.iter().map(|part| part.as_deref().unwrap_or("")).collect();
                    if joined.len() != meta.l || parts.iter().any(Option::is_none) {
                        return None;
                    }
                    let bytes = base64::engine::general_purpose::STANDARD.decode(joined.as_bytes()).ok()?;
                    Some(Some(String::from_utf8_lossy(&bytes).into_owned()))
                })(),
            };
            if let Some(found) = found {
                let parsed = found.as_deref().map(parse);
                let mut state = STATE.lock();
                if state.cache.cached_at == 0 && state.generation == generation {
                    match &parsed {
                        Some(Err(())) => {}
                        Some(Ok(data)) => state.cache = Cache { data: data.clone(), cached_at: now_ms(), expired: false },
                        None => state.cache = Cache { data: None, cached_at: now_ms(), expired: false },
                    }
                }
                if state.last_known.is_none() {
                    if let Some(Ok(Some(data))) = parsed {
                        state.last_known = Some(data);
                    }
                }
            }
            true
        }
    };
    *STATE.lock().credman_probe.get_or_insert(answered)
}

pub(super) fn read() -> Option<Value> {
    if !available() {
        return None;
    }
    let (previous, generation) = {
        let state = STATE.lock();
        if now_ms() - state.cache.cached_at < CACHE_TTL_MS {
            return state.cache.data.clone();
        }
        (state.cache.clone(), state.generation)
    };
    let read = read_text(&Key::record()).and_then(|text| text.as_deref().map_or(Ok(None), parse).map_err(|()| "JSON Parse error: Unable to parse JSON string".to_string()));
    let mut state = STATE.lock();
    match read {
        Ok(data) => {
            if state.generation == generation {
                state.cache = Cache { data: data.clone(), cached_at: now_ms(), expired: false };
                state.last_known = data.clone();
            }
            data
        }
        Err(error) => {
            warn(&format!("[windows-credman] load failed: {error}"));
            if state.generation == generation && previous.cached_at != 0 {
                state.cache = Cache { cached_at: now_ms(), ..previous.clone() };
            }
            if previous.cached_at != 0 { previous.data } else { state.last_known.clone() }
        }
    }
}

pub(super) fn read_strict(inaccessible_fails: bool, unparsable_fails: bool) -> StrictRead {
    if !available() {
        return if inaccessible_fails { StrictRead::Failed } else { StrictRead::Absent };
    }
    let generation = STATE.lock().generation;
    let text = match read_text(&Key::record()) {
        Ok(text) => text,
        Err(error) => {
            warn(&format!("[windows-credman] strict load failed: {error}"));
            return StrictRead::Failed;
        }
    };
    let data = match text.as_deref().map_or(Ok(None), parse) {
        Ok(data) => data,
        Err(()) if unparsable_fails => return StrictRead::Failed,
        Err(()) => None,
    };
    let mut state = STATE.lock();
    if state.generation == generation {
        let previous = state.cache.clone();
        let next = if data.is_some() || (previous.expired && text.is_none()) { Cache { data: data.clone(), cached_at: now_ms(), expired: false } } else { Cache { cached_at: now_ms(), ..previous } };
        if next.data.is_some() {
            state.last_known = next.data.clone();
        }
        state.cache = next;
    }
    match data {
        Some(data) => StrictRead::Present(data),
        None => StrictRead::Absent,
    }
}

pub(super) struct Written {
    pub(super) success: bool,
    pub(super) may_have_written: bool,
}

pub(super) fn update(value: &Value) -> Written {
    if !available() {
        return Written { success: false, may_have_written: false };
    }
    super::drop_cache();
    let key = Key::record();
    let text = serde_json::to_string(value).unwrap_or_default();
    match write_text(&key, &text) {
        Ok(()) => {}
        Err(failure) => {
            let message = match failure {
                Ok(Oversize(message)) | Err(message) => message,
            };
            warn(&format!("[windows-credman] store failed: {message}"));
            return Written { success: false, may_have_written: false };
        }
    }
    if read_text(&key).ok().flatten().as_deref() != Some(text.as_str()) {
        warn("[windows-credman] store failed: what was read back is not what was saved");
        return Written { success: false, may_have_written: true };
    }
    let mut state = STATE.lock();
    state.cache = Cache { data: Some(value.clone()), cached_at: now_ms(), expired: false };
    state.last_known = Some(value.clone());
    state.generation += 1;
    Written { success: true, may_have_written: false }
}

pub(super) fn delete() -> bool {
    super::drop_cache();
    STATE.lock().last_known = None;
    match remove_all(&Key::record()) {
        Ok(()) => {
            let mut state = STATE.lock();
            state.cache = Cache { data: None, cached_at: now_ms(), expired: false };
            state.last_known = None;
            state.generation += 1;
            true
        }
        Err(error) => {
            warn(&format!("[windows-credman] remove failed: {error}"));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static SERIAL: Mutex<()> = Mutex::new(());

    fn fresh() -> (parking_lot::MutexGuard<'static, ()>, Arc<MemorySecrets>) {
        let guard = SERIAL.lock();
        let store = Arc::new(MemorySecrets::default());
        use_backend(store.clone());
        super::super::drop_cache();
        STATE.lock().last_known = None;
        (guard, store)
    }

    fn names(store: &MemorySecrets) -> Vec<String> {
        store.entries.lock().keys().map(|target| target.rsplit('/').next().unwrap_or(target).to_string()).collect()
    }

    #[test]
    fn a_small_record_is_one_credential_and_reads_back() {
        let (_guard, store) = fresh();
        let record = json!({"claudeAiOauth": {"accessToken": "a", "refreshToken": "r"}});
        assert!(update(&record).success);
        assert_eq!(names(&store), vec![ACCOUNT.to_string()]);
        super::super::drop_cache();
        assert!(matches!(read_strict(false, false), StrictRead::Present(found) if found == record));
    }

    #[test]
    fn a_large_record_is_chunked_and_shrinking_it_clears_the_chunks() {
        let (_guard, store) = fresh();
        let big = json!({"mcpOAuth": {"s": {"accessToken": "t".repeat(6000)}}});
        assert!(update(&big).success);
        let text = serde_json::to_string(&big).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&text);
        let count = encoded.len().div_ceil(CHUNK);
        let mut expected: Vec<String> = (0..count).map(|index| format!("{ACCOUNT}#{index}")).collect();
        expected.push(format!("{ACCOUNT}#m"));
        expected.sort();
        assert_eq!(names(&store), expected);
        let meta = store.get(&service_for(CREDENTIALS_ITEM), &format!("{ACCOUNT}#m")).unwrap().unwrap();
        assert_eq!(meta, format!("{{\"n\":{count},\"l\":{}}}", encoded.len()));
        super::super::drop_cache();
        assert_eq!(read(), Some(big));

        let small = json!({"claudeAiOauth": {"accessToken": "a"}});
        assert!(update(&small).success);
        assert_eq!(names(&store), vec![ACCOUNT.to_string()]);
    }

    #[test]
    fn a_record_past_the_chunk_limit_is_refused_and_nothing_is_written() {
        let (_guard, store) = fresh();
        let huge = json!({"x": "y".repeat(MAX_CHUNKS * CHUNK)});
        let written = update(&huge);
        assert!(!written.success && !written.may_have_written);
        assert!(names(&store).is_empty());
    }

    #[test]
    fn delete_clears_chunks_a_cut_short_write_left_behind() {
        let (_guard, store) = fresh();
        let service = service_for(CREDENTIALS_ITEM);
        store.set(&service, ACCOUNT, "{}").unwrap();
        store.set(&service, &format!("{ACCOUNT}#p"), "3").unwrap();
        for index in 0..5 {
            store.set(&service, &format!("{ACCOUNT}#{index}"), "QUFB").unwrap();
        }
        assert!(delete());
        assert!(names(&store).is_empty());
    }

    #[test]
    fn inconsistent_chunks_fail_a_strict_read() {
        let (_guard, store) = fresh();
        let service = service_for(CREDENTIALS_ITEM);
        store.set(&service, &format!("{ACCOUNT}#m"), r#"{"n":2,"l":8}"#).unwrap();
        store.set(&service, &format!("{ACCOUNT}#0"), "QUFB").unwrap();
        assert!(matches!(read_strict(false, false), StrictRead::Failed));
    }
}
