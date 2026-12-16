// Each platform reads its own half; tests read both.
#![cfg_attr(not(test), allow(dead_code))]

use super::chain::{name_key, parse};

const RESULT_TRUST_ROOT: i32 = 1;
const RESULT_TRUST_AS_ROOT: i32 = 2;
const RESULT_DENY: i32 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Domain {
    User,
    Admin,
}

const DOMAINS: [Domain; 2] = [Domain::User, Domain::Admin];

#[derive(Clone, Debug, Default)]
pub(super) struct TrustEntry {
    pub(super) application: bool,
    pub(super) policy_string: bool,
    pub(super) policy_ssl: Option<bool>,
    pub(super) result: Option<Option<i32>>,
}

#[derive(Clone, Debug)]
pub(super) enum Settings {
    Missing,
    Failed,
    Listed(Vec<TrustEntry>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Trusted,
    Distrusted,
    Unspecified,
}

fn entry_status(entry: &TrustEntry, self_issued: bool) -> Status {
    if entry.application || entry.policy_string || entry.policy_ssl == Some(false) {
        return Status::Unspecified;
    }
    match entry.result {
        None | Some(None) => Status::Unspecified,
        Some(Some(RESULT_DENY)) => Status::Distrusted,
        Some(Some(result)) if self_issued && (result == RESULT_TRUST_ROOT || result == RESULT_TRUST_AS_ROOT) => Status::Trusted,
        Some(Some(RESULT_TRUST_AS_ROOT)) if !self_issued => Status::Trusted,
        Some(Some(_)) => Status::Unspecified,
    }
}

fn settings_status(entries: &[TrustEntry], self_issued: bool) -> Status {
    if entries.is_empty() {
        return if self_issued { Status::Trusted } else { Status::Unspecified };
    }
    entries.iter().map(|entry| entry_status(entry, self_issued)).find(|status| *status != Status::Unspecified).unwrap_or(Status::Unspecified)
}

fn trusted_for_tls(self_issued: bool, mut settings: impl FnMut(Domain) -> Settings, mut verifies: impl FnMut() -> bool) -> bool {
    let mut evaluated = false;
    for domain in DOMAINS {
        match settings(domain) {
            Settings::Failed => continue,
            Settings::Listed(entries) => match settings_status(&entries, self_issued) {
                Status::Trusted => return true,
                Status::Distrusted => return false,
                Status::Unspecified => {}
            },
            Settings::Missing => {
                if !evaluated {
                    if verifies() {
                        return true;
                    }
                    evaluated = true;
                }
            }
        }
    }
    false
}

pub(super) fn keychain_roots<C>(
    certificates: &[C],
    der: impl Fn(&C) -> Option<Vec<u8>>,
    settings: impl Fn(&C, Domain) -> Settings,
    verifies: impl Fn(&C) -> bool,
) -> Vec<Vec<u8>> {
    let mut roots = Vec::new();
    for certificate in certificates {
        let Some(bytes) = der(certificate) else { continue };
        let Some(parsed) = parse(&bytes) else { continue };
        let self_issued = name_key(parsed.subject) == name_key(parsed.issuer);
        if trusted_for_tls(self_issued, |domain| settings(certificate, domain), || verifies(certificate)) {
            roots.push(bytes);
        }
    }
    roots
}

#[derive(Clone, Debug)]
pub(super) enum Usage {
    Unreadable,
    Any,
    Listed(Vec<String>),
}

const SERVER_AUTH: &str = "1.3.6.1.5.5.7.3.1";
const ANY_USAGE: &str = "2.5.29.37.0";

fn server_auth(usage: &Usage) -> bool {
    match usage {
        Usage::Unreadable => false,
        Usage::Any => true,
        Usage::Listed(oids) => oids.iter().any(|oid| oid == SERVER_AUTH || oid == ANY_USAGE),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Location {
    LocalMachine,
    LocalMachineGroupPolicy,
    LocalMachineEnterprise,
    CurrentUser,
    CurrentUserGroupPolicy,
}

pub(super) const WINDOWS_STORES: [(Location, &str); 13] = [
    (Location::LocalMachine, "ROOT"),
    (Location::LocalMachineGroupPolicy, "ROOT"),
    (Location::LocalMachineEnterprise, "ROOT"),
    (Location::CurrentUser, "ROOT"),
    (Location::CurrentUserGroupPolicy, "ROOT"),
    (Location::LocalMachine, "CA"),
    (Location::LocalMachineGroupPolicy, "CA"),
    (Location::LocalMachineEnterprise, "CA"),
    (Location::CurrentUser, "CA"),
    (Location::CurrentUserGroupPolicy, "CA"),
    (Location::LocalMachine, "TrustedPeople"),
    (Location::LocalMachineGroupPolicy, "TrustedPeople"),
    (Location::LocalMachineEnterprise, "TrustedPeople"),
];

pub(super) fn windows_roots(mut open: impl FnMut(Location, &str) -> Option<Vec<(Vec<u8>, Usage)>>) -> Vec<Vec<u8>> {
    let mut roots = Vec::new();
    for (location, name) in WINDOWS_STORES {
        for (der, usage) in open(location, name).unwrap_or_default() {
            if server_auth(&usage) {
                roots.push(der);
            }
        }
    }
    roots
}

#[cfg(any(target_os = "macos", windows))]
pub(super) fn platform_roots() -> Vec<Vec<u8>> {
    static ROOTS: std::sync::LazyLock<Vec<Vec<u8>>> = std::sync::LazyLock::new(platform::read);
    ROOTS.clone()
}

#[cfg(target_os = "macos")]
mod platform {

    use std::ffi::c_void;
    use std::os::raw::c_char;

    use super::{keychain_roots, Domain, Settings, TrustEntry};

    type CFTypeRef = *const c_void;
    type CFIndex = isize;
    type OSStatus = i32;
    type Boolean = u8;

    #[repr(C)]
    struct CFArrayCallBacks {
        version: CFIndex,
        retain: *const c_void,
        release: *const c_void,
        copy_description: *const c_void,
        equal: *const c_void,
    }

    #[repr(C)]
    struct CFDictionaryKeyCallBacks {
        version: CFIndex,
        retain: *const c_void,
        release: *const c_void,
        copy_description: *const c_void,
        equal: *const c_void,
        hash: *const c_void,
    }

    #[repr(C)]
    struct CFDictionaryValueCallBacks {
        version: CFIndex,
        retain: *const c_void,
        release: *const c_void,
        copy_description: *const c_void,
        equal: *const c_void,
    }

    const ERR_SEC_SUCCESS: OSStatus = 0;
    const ERR_SEC_ITEM_NOT_FOUND: OSStatus = -25300;
    const NUMBER_INT_TYPE: CFIndex = 9;
    const STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const DOMAIN_USER: u32 = 0;
    const DOMAIN_ADMIN: u32 = 1;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFTypeArrayCallBacks: CFArrayCallBacks;
        static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
        static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;
        static kCFBooleanTrue: CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
        fn CFArrayCreate(allocator: CFTypeRef, values: *const CFTypeRef, count: CFIndex, callbacks: *const CFArrayCallBacks) -> CFTypeRef;
        fn CFArrayGetCount(array: CFTypeRef) -> CFIndex;
        fn CFArrayGetValueAtIndex(array: CFTypeRef, index: CFIndex) -> CFTypeRef;
        fn CFDictionaryCreate(
            allocator: CFTypeRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            count: CFIndex,
            key_callbacks: *const CFDictionaryKeyCallBacks,
            value_callbacks: *const CFDictionaryValueCallBacks,
        ) -> CFTypeRef;
        fn CFDictionaryContainsKey(dictionary: CFTypeRef, key: CFTypeRef) -> Boolean;
        fn CFDictionaryGetValue(dictionary: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
        fn CFNumberGetValue(number: CFTypeRef, number_type: CFIndex, value: *mut c_void) -> Boolean;
        fn CFEqual(left: CFTypeRef, right: CFTypeRef) -> Boolean;
        fn CFDataGetLength(data: CFTypeRef) -> CFIndex;
        fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
        fn CFStringCreateWithCString(allocator: CFTypeRef, text: *const c_char, encoding: u32) -> CFTypeRef;
    }

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecClass: CFTypeRef;
        static kSecClassCertificate: CFTypeRef;
        static kSecMatchLimit: CFTypeRef;
        static kSecMatchLimitAll: CFTypeRef;
        static kSecReturnRef: CFTypeRef;
        static kSecPolicyOid: CFTypeRef;
        static kSecPolicyAppleSSL: CFTypeRef;
        fn SecItemCopyMatching(query: CFTypeRef, result: *mut CFTypeRef) -> OSStatus;
        fn SecCertificateCopyData(certificate: CFTypeRef) -> CFTypeRef;
        fn SecTrustSettingsCopyTrustSettings(certificate: CFTypeRef, domain: u32, settings: *mut CFTypeRef) -> OSStatus;
        fn SecPolicyCreateBasicX509() -> CFTypeRef;
        fn SecPolicyCopyProperties(policy: CFTypeRef) -> CFTypeRef;
        fn SecTrustCreateWithCertificates(certificates: CFTypeRef, policies: CFTypeRef, trust: *mut CFTypeRef) -> OSStatus;
        fn SecTrustSetNetworkFetchAllowed(trust: CFTypeRef, allowed: Boolean) -> OSStatus;
        fn SecTrustEvaluateWithError(trust: CFTypeRef, error: *mut CFTypeRef) -> bool;
    }

    struct Owned(CFTypeRef);

    impl Owned {
        fn new(object: CFTypeRef) -> Option<Owned> {
            // Built only for a non-null object: dropping one releases it.
            if object.is_null() {
                None
            } else {
                Some(Owned(object))
            }
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: `Owned` holds a non-null object this code created or copied.
            unsafe { CFRelease(self.0) }
        }
    }

    struct Keys {
        application: Owned,
        policy: Owned,
        policy_string: Owned,
        result: Owned,
    }

    fn string(text: &std::ffi::CStr) -> Option<Owned> {
        // SAFETY: `text` is NUL-terminated; a null allocator is the default.
        Owned::new(unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), STRING_ENCODING_UTF8) })
    }

    fn keys() -> Option<Keys> {
        Some(Keys {
            application: string(c"kSecTrustSettingsApplication")?,
            policy: string(c"kSecTrustSettingsPolicy")?,
            policy_string: string(c"kSecTrustSettingsPolicyString")?,
            result: string(c"kSecTrustSettingsResult")?,
        })
    }

    /// One trust-settings dictionary's fields.
    ///
    /// SAFETY: `entry` is a live CFDictionary.
    unsafe fn entry(keys: &Keys, entry: CFTypeRef) -> TrustEntry {
        let has = |key: &Owned| CFDictionaryContainsKey(entry, key.0) != 0;
        let policy_ssl = has(&keys.policy).then(|| {
            let policy = CFDictionaryGetValue(entry, keys.policy.0);
            if policy.is_null() {
                return false;
            }
            let Some(properties) = Owned::new(SecPolicyCopyProperties(policy)) else { return false };
            let oid = CFDictionaryGetValue(properties.0, kSecPolicyOid);
            !oid.is_null() && CFEqual(oid, kSecPolicyAppleSSL) != 0
        });
        let result = has(&keys.result).then(|| {
            let number = CFDictionaryGetValue(entry, keys.result.0);
            let mut value: i32 = 0;
            (!number.is_null() && CFNumberGetValue(number, NUMBER_INT_TYPE, (&raw mut value).cast()) != 0).then_some(value)
        });
        TrustEntry { application: has(&keys.application), policy_string: has(&keys.policy_string), policy_ssl, result }
    }

    /// SAFETY: `certificate` is a live SecCertificate.
    unsafe fn settings(keys: &Keys, certificate: CFTypeRef, domain: Domain) -> Settings {
        let domain = match domain {
            Domain::User => DOMAIN_USER,
            Domain::Admin => DOMAIN_ADMIN,
        };
        let mut array: CFTypeRef = std::ptr::null();
        let status = SecTrustSettingsCopyTrustSettings(certificate, domain, &mut array);
        let array = Owned::new(array);
        if status != ERR_SEC_SUCCESS && status != ERR_SEC_ITEM_NOT_FOUND {
            return Settings::Failed;
        }
        match array {
            Some(array) if status == ERR_SEC_SUCCESS => {
                Settings::Listed((0..CFArrayGetCount(array.0)).map(|index| entry(keys, CFArrayGetValueAtIndex(array.0, index))).collect())
            }
            _ => Settings::Missing,
        }
    }

    /// `IsCertificateTrustValid`: the certificate alone verifies under the
    /// basic X.509 policy, without fetching anything.
    ///
    /// SAFETY: `certificate` is a live SecCertificate.
    unsafe fn verifies(certificate: CFTypeRef) -> bool {
        let values = [certificate];
        let Some(certificates) = Owned::new(CFArrayCreate(std::ptr::null(), values.as_ptr(), 1, &raw const kCFTypeArrayCallBacks)) else { return false };
        let Some(policy) = Owned::new(SecPolicyCreateBasicX509()) else { return false };
        let mut trust: CFTypeRef = std::ptr::null();
        let status = SecTrustCreateWithCertificates(certificates.0, policy.0, &mut trust);
        let Some(trust) = Owned::new(trust).filter(|_| status == ERR_SEC_SUCCESS) else { return false };
        SecTrustSetNetworkFetchAllowed(trust.0, 0);
        SecTrustEvaluateWithError(trust.0, std::ptr::null_mut())
    }

    /// SAFETY: `certificate` is a live SecCertificate.
    unsafe fn der(certificate: CFTypeRef) -> Option<Vec<u8>> {
        let data = Owned::new(SecCertificateCopyData(certificate))?;
        let length = usize::try_from(CFDataGetLength(data.0)).ok()?;
        let bytes = CFDataGetBytePtr(data.0);
        (!bytes.is_null()).then(|| std::slice::from_raw_parts(bytes, length).to_vec())
    }

    pub(super) fn read() -> Vec<Vec<u8>> {
        let Some(keys) = keys() else { return Vec::new() };
        // SAFETY: every object below is created or copied here and released
        // by `Owned`; the certificates are borrowed from `found`, which
        // outlives their use.
        unsafe {
            let query_keys = [kSecClass, kSecMatchLimit, kSecReturnRef];
            let query_values = [kSecClassCertificate, kSecMatchLimitAll, kCFBooleanTrue];
            let Some(query) = Owned::new(CFDictionaryCreate(
                std::ptr::null(),
                query_keys.as_ptr(),
                query_values.as_ptr(),
                3,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )) else {
                return Vec::new();
            };
            let mut found: CFTypeRef = std::ptr::null();
            let status = SecItemCopyMatching(query.0, &mut found);
            let Some(found) = Owned::new(found) else { return Vec::new() };
            if status != ERR_SEC_SUCCESS {
                return Vec::new();
            }
            let certificates: Vec<CFTypeRef> = (0..CFArrayGetCount(found.0)).map(|index| CFArrayGetValueAtIndex(found.0, index)).collect();
            keychain_roots(&certificates, |certificate| der(*certificate), |certificate, domain| settings(&keys, *certificate, domain), |certificate| verifies(*certificate))
        }
    }
}

#[cfg(windows)]
mod platform {

    use std::ffi::c_void;

    use super::{windows_roots, Location, Usage};

    #[repr(C)]
    struct CertContext {
        encoding_type: u32,
        encoded: *const u8,
        encoded_len: u32,
        info: *const c_void,
        store: *const c_void,
    }

    #[repr(C)]
    struct EnhancedKeyUsage {
        count: u32,
        identifiers: *const *const std::os::raw::c_char,
    }

    const PROV_SYSTEM_W: usize = 10;
    const OPEN_EXISTING: u32 = 0x4000;
    const READ_ONLY: u32 = 0x8000;
    const NOT_FOUND: i32 = 0x8009_2004_u32 as i32;

    #[link(name = "crypt32")]
    extern "system" {
        fn CertOpenStore(provider: *const i8, encoding_type: u32, crypt_provider: usize, flags: u32, parameter: *const c_void) -> *mut c_void;
        fn CertEnumCertificatesInStore(store: *mut c_void, previous: *const CertContext) -> *const CertContext;
        fn CertCloseStore(store: *mut c_void, flags: u32) -> i32;
        fn CertGetEnhancedKeyUsage(context: *const CertContext, flags: u32, usage: *mut EnhancedKeyUsage, size: *mut u32) -> i32;
    }

    fn location_flag(location: Location) -> u32 {
        let id: u32 = match location {
            Location::CurrentUser => 1,
            Location::LocalMachine => 2,
            Location::CurrentUserGroupPolicy => 7,
            Location::LocalMachineGroupPolicy => 8,
            Location::LocalMachineEnterprise => 9,
        };
        id << 16
    }

    /// SAFETY: `context` is a live certificate context.
    unsafe fn usage(context: *const CertContext) -> Usage {
        let mut size: u32 = 0;
        if CertGetEnhancedKeyUsage(context, 0, std::ptr::null_mut(), &mut size) == 0 {
            return Usage::Unreadable;
        }
        // Eight-byte words keep the structure's pointers aligned.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
        let usage = buffer.as_mut_ptr().cast::<EnhancedKeyUsage>();
        if CertGetEnhancedKeyUsage(context, 0, usage, &mut size) == 0 {
            return Usage::Unreadable;
        }
        let count = (*usage).count as usize;
        if count == 0 {
            return if std::io::Error::last_os_error().raw_os_error() == Some(NOT_FOUND) { Usage::Any } else { Usage::Listed(Vec::new()) };
        }
        Usage::Listed(
            std::slice::from_raw_parts((*usage).identifiers, count)
                .iter()
                .filter(|oid| !oid.is_null())
                .map(|oid| std::ffi::CStr::from_ptr(*oid).to_string_lossy().into_owned())
                .collect(),
        )
    }

    fn open(location: Location, name: &str) -> Option<Vec<(Vec<u8>, Usage)>> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: the store is opened read-only and closed below; each
        // context is read before the next enumeration call frees it.
        unsafe {
            let store = CertOpenStore(PROV_SYSTEM_W as *const i8, 0, 0, location_flag(location) | OPEN_EXISTING | READ_ONLY, wide.as_ptr().cast());
            if store.is_null() {
                return None;
            }
            let mut found = Vec::new();
            let mut context: *const CertContext = std::ptr::null();
            loop {
                context = CertEnumCertificatesInStore(store, context);
                if context.is_null() {
                    break;
                }
                let der = std::slice::from_raw_parts((*context).encoded, (*context).encoded_len as usize).to_vec();
                found.push((der, usage(context)));
            }
            CertCloseStore(store, 0);
            Some(found)
        }
    }

    pub(super) fn read() -> Vec<Vec<u8>> {
        windows_roots(open)
    }
}

#[cfg(test)]
#[path = "system_tests.rs"]
mod tests;
