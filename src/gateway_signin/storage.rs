use serde_json::Value;

#[derive(Debug)]
pub(crate) struct WriteFailed(pub String);

#[cfg(not(test))]
pub(crate) fn read() -> Value {
    crate::oauth::read_credentials()
}

#[cfg(not(test))]
pub(crate) fn read_strict() -> Option<Value> {
    match crate::oauth::read_credentials_strict(crate::keychain::Inaccessible::FailureIfTransient) {
        crate::keychain::StrictRead::Present(value) => Some(value),
        crate::keychain::StrictRead::Absent => Some(serde_json::json!({})),
        crate::keychain::StrictRead::Failed => None,
    }
}

#[cfg(not(test))]
pub(crate) fn mutate(edit: impl FnOnce(&mut Value) -> bool) -> Result<bool, WriteFailed> {
    crate::oauth::mutate_credentials(edit).map_err(|error| WriteFailed(error.to_string()))
}

#[cfg(test)]
thread_local! {
    static STORE: std::cell::RefCell<Value> = std::cell::RefCell::new(serde_json::json!({}));
    pub(crate) static FAILING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn read() -> Value {
    STORE.with(|store| store.borrow().clone())
}

#[cfg(test)]
pub(crate) fn read_strict() -> Option<Value> {
    (!FAILING.with(std::cell::Cell::get)).then(read)
}

#[cfg(test)]
pub(crate) fn mutate(edit: impl FnOnce(&mut Value) -> bool) -> Result<bool, WriteFailed> {
    if FAILING.with(std::cell::Cell::get) {
        return Err(WriteFailed("The credential store could not be read; nothing was written".into()));
    }
    let mut root = read();
    if !root.is_object() {
        root = serde_json::json!({});
    }
    if !edit(&mut root) {
        return Ok(false);
    }
    STORE.with(|store| *store.borrow_mut() = root);
    Ok(true)
}

#[cfg(test)]
pub(crate) fn reset() {
    STORE.with(|store| *store.borrow_mut() = serde_json::json!({}));
    FAILING.with(|failing| failing.set(false));
}

pub(crate) const PIN_STORE_SYMLINK: &str = "gateway TLS pin store refused: the credentials file is a symlink";
pub(crate) const PIN_STORE_UNREADABLE: &str = "gateway TLS pin store unreadable: the credentials file could not be read";

pub(crate) fn pinned_fingerprint(hostname: &str) -> Result<Option<String>, String> {
    let record = read();
    if let Some(pin) = record.pointer(&format!("/gatewayTrust/{}", escape(hostname))).and_then(Value::as_str) {
        return Ok(Some(pin.to_string()));
    }
    if record.as_object().is_some_and(|map| !map.is_empty()) {
        return Ok(None);
    }
    match read_strict() {
        Some(record) => Ok(record.pointer(&format!("/gatewayTrust/{}", escape(hostname))).and_then(Value::as_str).map(str::to_string)),
        None => Err(PIN_STORE_UNREADABLE.to_string()),
    }
}

pub(crate) fn request_pin(url: &str, pinned: bool) -> Result<Option<String>, String> {
    if !pinned {
        return Ok(None);
    }
    let host = super::address::hostname(url);
    if url.starts_with("http://") && super::address::loopback_name(&host) {
        return Ok(Some(super::tls::HTTP_LOOPBACK.into()));
    }
    let pin = pinned_fingerprint(&host)?.ok_or_else(|| PIN_STORE_UNREADABLE.to_string())?;
    Ok(Some(pin))
}

pub(crate) fn save_pin(hostname: &str, fingerprint: &str) -> Result<(), String> {
    mutate(|root| {
        let map = root.as_object_mut().expect("object");
        let trust = map.entry("gatewayTrust").or_insert_with(|| serde_json::json!({}));
        if !trust.is_object() {
            *trust = serde_json::json!({});
        }
        trust[hostname] = Value::String(fingerprint.to_string());
        true
    })
    .map(|_| ())
    .map_err(|WriteFailed(warning)| format!("Failed to persist gateway TLS pin: {warning}"))
}

pub(crate) fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}
