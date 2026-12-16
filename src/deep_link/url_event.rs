use std::ffi::{c_char, c_void, CStr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

type Id = *mut c_void;
type Sel = *mut c_void;

const GET_URL: u32 = u32::from_be_bytes(*b"GURL");
const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const ANY_EVENT: u64 = u64::MAX;
const TURN: f64 = 0.1;
const APPKIT: &CStr = c"/System/Library/Frameworks/AppKit.framework/AppKit";

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_allocateClassPair(superclass: Id, name: *const c_char, extra_bytes: usize) -> Id;
    fn objc_registerClassPair(class: Id);
    fn class_addMethod(class: Id, name: Sel, imp: *const c_void, types: *const c_char) -> bool;
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
    fn objc_msgSend();
}

static RECEIVED: Mutex<Option<String>> = Mutex::new(None);

unsafe fn class(name: &CStr) -> Id {
    objc_getClass(name.as_ptr())
}

unsafe fn sel(name: &CStr) -> Sel {
    sel_registerName(name.as_ptr())
}

macro_rules! send {
    ($receiver:expr, $selector:expr $(, $arg:expr => $ty:ty)* ; $ret:ty) => {{
        let function: unsafe extern "C" fn(Id, Sel $(, $ty)*) -> $ret =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        function($receiver, $selector $(, $arg)*)
    }};
}

extern "C" fn handle_get_url(_this: Id, _cmd: Sel, event: Id, _reply: Id) {
    unsafe {
        let descriptor = send!(event, sel(c"paramDescriptorForKeyword:"), DIRECT_OBJECT => u32; Id);
        if descriptor.is_null() {
            return;
        }
        let text = send!(descriptor, sel(c"stringValue"); Id);
        if text.is_null() {
            return;
        }
        let utf8 = send!(text, sel(c"UTF8String"); *const c_char);
        if utf8.is_null() {
            return;
        }
        let link = CStr::from_ptr(utf8).to_string_lossy().into_owned();
        *RECEIVED.lock().unwrap_or_else(|error| error.into_inner()) = Some(link);
    }
}

pub(super) fn wait_for_url(timeout: Duration) -> Option<String> {
    unsafe {
        if libc::dlopen(APPKIT.as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL).is_null() {
            return None;
        }
        let mode = libc::dlsym(libc::RTLD_DEFAULT, c"NSDefaultRunLoopMode".as_ptr()) as *const Id;
        if mode.is_null() {
            return None;
        }
        let mode = *mode;
        let app = send!(class(c"NSApplication"), sel(c"sharedApplication"); Id);
        let handler_class = objc_allocateClassPair(class(c"NSObject"), c"ClaudeCodeURLEventHandler".as_ptr(), 0);
        if handler_class.is_null() {
            return None;
        }
        let selector = sel(c"handleGetURLEvent:withReplyEvent:");
        class_addMethod(handler_class, selector, handle_get_url as *const c_void, c"v@:@@".as_ptr());
        objc_registerClassPair(handler_class);
        let handler = send!(send!(handler_class, sel(c"alloc"); Id), sel(c"init"); Id);
        let manager = send!(class(c"NSAppleEventManager"), sel(c"sharedAppleEventManager"); Id);
        send!(
            manager,
            sel(c"setEventHandler:andSelector:forEventClass:andEventID:"),
            handler => Id,
            selector => Sel,
            GET_URL => u32,
            GET_URL => u32;
            ()
        );
        send!(app, sel(c"finishLaunching"); ());
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(link) = RECEIVED.lock().unwrap_or_else(|error| error.into_inner()).take() {
                return Some(link);
            }
            if Instant::now() >= deadline {
                return None;
            }
            let pool = objc_autoreleasePoolPush();
            let until = send!(class(c"NSDate"), sel(c"dateWithTimeIntervalSinceNow:"), TURN => f64; Id);
            let event = send!(
                app,
                sel(c"nextEventMatchingMask:untilDate:inMode:dequeue:"),
                ANY_EVENT => u64,
                until => Id,
                mode => Id,
                true => bool;
                Id
            );
            if !event.is_null() {
                send!(app, sel(c"sendEvent:"), event => Id; ());
            }
            objc_autoreleasePoolPop(pool);
        }
    }
}
