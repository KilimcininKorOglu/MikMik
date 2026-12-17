//! `security -i` has a fixed 4096-byte line buffer. Write larger items
//! directly to the same file keychain, never via a process argument.

use std::ffi::{c_char, c_void, CString};
use std::ptr::{null, null_mut};

type Ref = *const c_void;
const NOT_FOUND: i32 = -25300;
const PARAM: i32 = -50;

#[repr(C)]
struct Attribute {
    tag: u32,
    length: u32,
    data: Ref,
}

#[repr(C)]
struct Attributes {
    count: u32,
    attrs: *mut Attribute,
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecKeychainOpen(path: *const c_char, keychain: *mut Ref) -> i32;
    fn SecKeychainFindGenericPassword(keychain: Ref, service_len: u32, service: *const c_char,
        user_len: u32, user: *const c_char, length: *mut u32, data: *mut *mut c_void, item: *mut Ref) -> i32;
    fn SecKeychainItemModifyAttributesAndData(item: Ref, attrs: *const Attributes, length: u32, data: Ref) -> i32;
    fn SecTrustedApplicationCreateFromPath(path: *const c_char, app: *mut Ref) -> i32;
    fn SecAccessCreate(label: Ref, trusted: Ref, access: *mut Ref) -> i32;
    fn SecKeychainItemCreateFromContent(class: u32, attrs: *mut Attributes, length: u32, data: Ref,
        keychain: Ref, access: Ref, item: *mut Ref) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: Ref);
    fn CFStringCreateWithBytes(allocator: Ref, bytes: *const u8, length: isize, encoding: u32, external: u8) -> Ref;
}

struct Owned(Ref);

impl Owned {
    fn new(object: Ref) -> Result<Self, i32> {
        if object.is_null() { Err(PARAM) } else { Ok(Self(object)) }
    }

    fn out(create: impl FnOnce(*mut Ref) -> i32) -> Result<Self, i32> {
        let mut object = null();
        match create(&mut object) {
            0 => Self::new(object),
            status => Err(status),
        }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // Each successful Create, Open or Find returned one retained object.
        unsafe { CFRelease(self.0) }
    }
}

pub(super) fn write(user: &str, service: &str, data: &str, path: Option<&str>) -> Result<(), i32> {
    let service_len = u32::try_from(service.len()).map_err(|_| PARAM)?;
    let user_len = u32::try_from(user.len()).map_err(|_| PARAM)?;
    let length = u32::try_from(data.len()).map_err(|_| PARAM)?;
    let bytes = data.as_ptr().cast();
    // Security uses explicit byte lengths (except for the keychain and app
    // paths). All buffers and retained objects live through the synchronous
    // calls. Null keychain means search the user's list / add to the default.
    unsafe {
        let opened = path.map(|path| {
            let path = CString::new(path).map_err(|_| PARAM)?;
            Owned::out(|out| SecKeychainOpen(path.as_ptr(), out))
        }).transpose()?;
        let keychain = opened.as_ref().map_or(null(), |key| key.0);
        let found = Owned::out(|out| SecKeychainFindGenericPassword(keychain,
            service_len, service.as_ptr().cast(), user_len, user.as_ptr().cast(), null_mut(), null_mut(), out));
        let status = match found {
            Ok(item) => SecKeychainItemModifyAttributesAndData(item.0, null(), length, bytes),
            Err(NOT_FOUND) => {
                // Match the reader's ACL on creation. Updating an existing
                // item above never replaces its access control list.
                let app = Owned::out(|out| SecTrustedApplicationCreateFromPath(c"/usr/bin/security".as_ptr(), out))?;
                let trusted = Owned::new(crate::platform::cf_singleton(app.0))?;
                const UTF8: u32 = 0x0800_0100;
                let label = Owned::new(CFStringCreateWithBytes(null(), service.as_ptr(), service_len as isize, UTF8, 0))?;
                let access = Owned::out(|out| SecAccessCreate(label.0, trusted.0, out))?;
                let mut attrs = [
                    Attribute { tag: u32::from_be_bytes(*b"labl"), length: service_len, data: service.as_ptr().cast() },
                    Attribute { tag: u32::from_be_bytes(*b"svce"), length: service_len, data: service.as_ptr().cast() },
                    Attribute { tag: u32::from_be_bytes(*b"acct"), length: user_len, data: user.as_ptr().cast() },
                ];
                let mut list = Attributes { count: attrs.len() as u32, attrs: attrs.as_mut_ptr() };
                SecKeychainItemCreateFromContent(u32::from_be_bytes(*b"genp"), &mut list, length, bytes,
                    keychain, access.0, null_mut())
            }
            Err(status) => status,
        };
        if status == 0 { Ok(()) } else { Err(status) }
    }
}
