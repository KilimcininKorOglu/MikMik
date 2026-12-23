//! The phones and browsers that may use the relay. A device gets its own
//! credential, and the relay stores only the digest of it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::state::{refuse, Refusal};
use crate::http_service::session::{base64url, constant_time_eq, random_bytes, random_token, sha256, sha256_hex};

const MAX_DEVICES: usize = 64;
const MAX_CODES: usize = 32;
const NAME_CHARS: usize = 100;
pub const CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Web,
    Ios,
    Android,
}

impl Kind {
    pub fn read(text: &str) -> Option<Kind> {
        match text {
            "web" => Some(Kind::Web),
            "ios" => Some(Kind::Ios),
            "android" => Some(Kind::Android),
            _ => None,
        }
    }

    /// The platform name that a session takes as a person.
    pub fn platform(self) -> &'static str {
        match self {
            Kind::Web => "web_claude_ai",
            Kind::Ios => "ios",
            Kind::Android => "android",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    digest: String,
    created_at: String,
}

impl Device {
    pub fn view(&self, current: bool) -> Value {
        json!({"id": self.id, "name": self.name, "kind": self.kind, "created_at": self.created_at, "current": current})
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    version: u32,
    /// The digest of the shared token. Another token revokes every device.
    token: String,
    devices: Vec<Device>,
}

pub struct Devices {
    path: PathBuf,
    token: String,
    list: Mutex<Vec<Device>>,
    codes: Mutex<HashMap<Vec<u8>, Instant>>,
}

fn read(path: &Path) -> Result<Option<Saved>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    serde_json::from_str(&text).map(Some).map_err(|error| format!("{} is not valid: {error}", path.display()))
}

impl Devices {
    pub fn open(directory: &Path, token: &str) -> Result<Devices, String> {
        let path = directory.join("devices.json");
        let token = sha256_hex(token);
        let list = match read(&path)? {
            Some(saved) if saved.version != 1 => return Err(format!("{} has the unknown version {}", path.display(), saved.version)),
            Some(saved) if saved.token == token => saved.devices,
            _ => Vec::new(),
        };
        let devices = Devices { path, token, list: Mutex::new(list), codes: Mutex::default() };
        // A directory that cannot be written stops the relay at its start.
        devices.save(&devices.list.lock())?;
        Ok(devices)
    }

    fn save(&self, list: &[Device]) -> Result<(), String> {
        let saved = Saved { version: 1, token: self.token.clone(), devices: list.to_vec() };
        let text = serde_json::to_string_pretty(&saved).map_err(|error| error.to_string())?;
        crate::config::write_private_atomic(&self.path, text.as_bytes()).map_err(|error| format!("cannot write {}: {error}", self.path.display()))
    }

    /// Makes a code that signs one device in, once.
    pub fn new_code(&self, now: Instant) -> String {
        let mut codes = self.codes.lock();
        codes.retain(|_, ends| *ends > now);
        if codes.len() >= MAX_CODES {
            let oldest = codes.iter().min_by_key(|(_, ends)| **ends).map(|(code, _)| code.clone());
            if let Some(oldest) = oldest {
                codes.remove(&oldest);
            }
        }
        let code = base64url(&random_bytes(16));
        codes.insert(sha256(code.as_bytes()), now + CODE_LIFETIME);
        code
    }

    pub fn take_code(&self, code: &str, now: Instant) -> bool {
        self.codes.lock().remove(&sha256(code.as_bytes())).is_some_and(|ends| ends > now)
    }

    /// Adds a device and gives its credential, which is shown only here.
    pub fn add(&self, name: &str, kind: Kind) -> Result<(Device, String), Refusal> {
        let mut list = self.list.lock();
        if list.len() >= MAX_DEVICES {
            return refuse(409, "too_many_devices", "The relay has too many devices. Remove one first.");
        }
        let name: String = name.chars().filter(|ch| !ch.is_control()).take(NAME_CHARS).collect();
        let secret = random_token();
        let device = Device {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: if name.trim().is_empty() { "Unnamed device".to_string() } else { name.trim().to_string() },
            kind,
            digest: sha256_hex(&secret),
            created_at: crate::transcript::now_iso(),
        };
        list.push(device.clone());
        if let Err(error) = self.save(&list) {
            list.pop();
            return not_saved(&error);
        }
        let credential = format!("{}.{secret}", device.id);
        Ok((device, credential))
    }

    pub fn find(&self, credential: &str) -> Option<Device> {
        let (id, secret) = credential.split_once('.')?;
        let digest = sha256_hex(secret);
        self.list.lock().iter().find(|device| device.id == id && constant_time_eq(device.digest.as_bytes(), digest.as_bytes())).cloned()
    }

    pub fn has(&self, id: &str) -> bool {
        self.list.lock().iter().any(|device| device.id == id)
    }

    pub fn remove(&self, id: &str) -> Result<(), Refusal> {
        let mut list = self.list.lock();
        let Some(index) = list.iter().position(|device| device.id == id) else {
            return refuse(404, "device_not_found", "The relay does not have this device.");
        };
        let removed = list.remove(index);
        if let Err(error) = self.save(&list) {
            list.insert(index, removed);
            return not_saved(&error);
        }
        Ok(())
    }

    pub fn views(&self, current: &str) -> Vec<Value> {
        self.list.lock().iter().map(|device| device.view(device.id == current)).collect()
    }
}

fn not_saved<T>(error: &str) -> Result<T, Refusal> {
    eprintln!("mikmik relay: {error}");
    refuse(500, "not_saved", "The relay could not save its device list.")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "an-example-shared-token-0123456789";

    fn open(directory: &Path, token: &str) -> Devices {
        Devices::open(directory, token).expect("the device list opens")
    }

    #[test]
    fn a_device_stays_signed_in_after_a_restart_and_its_credential_is_not_on_disk() {
        let directory = tempfile::tempdir().unwrap();
        let (device, credential) = open(directory.path(), TOKEN).add("Phone", Kind::Ios).unwrap();
        let again = open(directory.path(), TOKEN);
        assert_eq!(again.find(&credential).map(|found| found.id), Some(device.id));
        let path = directory.path().join("devices.json");
        let text = std::fs::read_to_string(&path).unwrap();
        let (_, secret) = credential.split_once('.').unwrap();
        assert!(!text.contains(secret) && !text.contains(TOKEN), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn another_shared_token_revokes_every_device() {
        let directory = tempfile::tempdir().unwrap();
        let (_, credential) = open(directory.path(), TOKEN).add("Phone", Kind::Web).unwrap();
        assert!(open(directory.path(), "another-shared-token-0123456789-xyz").find(&credential).is_none());
        // The first token does not bring them back.
        assert!(open(directory.path(), TOKEN).find(&credential).is_none());
    }

    #[test]
    fn a_wrong_or_removed_credential_finds_no_device() {
        let directory = tempfile::tempdir().unwrap();
        let devices = open(directory.path(), TOKEN);
        let (first, credential) = devices.add("First", Kind::Web).unwrap();
        let (second, other) = devices.add("Second", Kind::Web).unwrap();
        let (_, other_secret) = other.split_once('.').unwrap();
        for wrong in ["", ".", &first.id, &format!("{}.", first.id), &format!("{}.{other_secret}", first.id), TOKEN] {
            assert!(devices.find(wrong).is_none(), "{wrong:?}");
        }
        assert_eq!(devices.remove("unknown").unwrap_err().status, 404);
        assert!(devices.has(&first.id) && devices.has(&second.id));
        devices.remove(&first.id).unwrap();
        assert!(devices.find(&credential).is_none());
        assert!(devices.find(&other).is_some());
        assert!(open(directory.path(), TOKEN).find(&credential).is_none());
    }

    #[test]
    fn a_code_works_once_and_for_five_minutes() {
        let directory = tempfile::tempdir().unwrap();
        let devices = open(directory.path(), TOKEN);
        let now = Instant::now();
        let code = devices.new_code(now);
        assert!(!devices.take_code("wrong", now));
        assert!(devices.take_code(&code, now + Duration::from_secs(299)));
        assert!(!devices.take_code(&code, now));
        let late = devices.new_code(now);
        assert!(!devices.take_code(&late, now + Duration::from_secs(300)));
    }

    #[test]
    fn a_damaged_device_list_stops_the_relay_and_stays_as_it_is() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        for damaged in ["{", r#"{"version": 2, "token": "", "devices": []}"#] {
            std::fs::write(&path, damaged).unwrap();
            assert!(Devices::open(directory.path(), TOKEN).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), damaged);
        }
    }
}
