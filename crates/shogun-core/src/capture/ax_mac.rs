//! macOS Accessibility sampler for [`super::context_watch`] (feature `desktop`, macOS only).
//!
//! Raw FFI to ApplicationServices, CoreFoundation and CoreGraphics; no new dependency. All AX
//! calls of the standalone watcher are confined here. Ownership follows the CoreFoundation
//! Create/Copy rule: every `*Copy*` / `*Create*` result is wrapped in [`Owned`] and released once.
//!
//! - Frontmost app: the system-wide element's `AXFocusedApplication`; the bundle id comes from the
//!   process path's enclosing `.app` via `CFBundle` (no AppKit).
//! - Window identity: `AXFocusedWindow` → `AXTitle`, `AXDocument`, `AXSubrole` (only
//!   `AXStandardWindow` is read).
//! - Content: [`super::walk_policy::walk`] over [`AxElement`], with roles from
//!   [`super::context_watch::classify_role`] so secure and secret-labelled fields, hidden elements,
//!   sheets and dialogs are never read, and elements of other processes are not followed.
//! - Events: an `AXObserver` on the frontmost app (focused / main window, title and value
//!   changes) wakes [`Sampler::wait`] early; otherwise the loop polls.
//! - Lock: `CGSessionCopyCurrentDictionary` (`CGSSessionScreenIsLocked`, `kCGSSessionOnConsoleKey`).

#![cfg(target_os = "macos")]
#![allow(non_upper_case_globals, non_snake_case)]

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::context_watch::{classify_role, Frontmost, Sampler, WindowMeta};
use super::secret_field::{reads_secret_hints, SECRET_HINT_ATTRIBUTES};
use super::walk_policy::{walk, AxNode, Limits, Role};

type CFTypeRef = *const c_void;
type CFIndex = isize;
type CFTypeID = usize;
type UniChar = u16;

#[repr(C)]
#[derive(Clone, Copy)]
struct CFRange {
    location: CFIndex,
    length: CFIndex,
}
type AXError = i32;
const kAXErrorSuccess: AXError = 0;
const kCFStringEncodingUTF8: u32 = 0x0800_0100;
/// Per-element AX messaging timeout (seconds), as in ShogunAI's adapter.
const MESSAGING_TIMEOUT: f32 = 0.1;
/// Longest attribute string read, in UTF-16 units; a longer value is cut to this prefix.
const MAX_ATTRIBUTE_UNITS: CFIndex = 64 * 1024;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateSystemWide() -> CFTypeRef;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(element: CFTypeRef, attribute: CFTypeRef, value: *mut CFTypeRef) -> AXError;
    fn AXUIElementCopyAttributeValues(
        element: CFTypeRef,
        attribute: CFTypeRef,
        index: CFIndex,
        max_values: CFIndex,
        values: *mut CFTypeRef,
    ) -> AXError;
    fn AXUIElementGetPid(element: CFTypeRef, pid: *mut i32) -> AXError;
    fn AXUIElementSetMessagingTimeout(element: CFTypeRef, seconds: f32) -> AXError;
    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXObserverCreate(
        pid: i32,
        callback: extern "C" fn(CFTypeRef, CFTypeRef, CFTypeRef, *mut c_void),
        observer: *mut CFTypeRef,
    ) -> AXError;
    fn AXObserverAddNotification(observer: CFTypeRef, element: CFTypeRef, notification: CFTypeRef, refcon: *mut c_void) -> AXError;
    fn AXObserverGetRunLoopSource(observer: CFTypeRef) -> CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopDefaultMode: CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    fn CFStringGetTypeID() -> CFTypeID;
    fn CFBooleanGetTypeID() -> CFTypeID;
    fn CFURLGetTypeID() -> CFTypeID;
    fn CFArrayGetTypeID() -> CFTypeID;
    fn CFBooleanGetValue(boolean: CFTypeRef) -> u8;
    fn CFArrayGetCount(array: CFTypeRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(array: CFTypeRef, index: CFIndex) -> CFTypeRef;
    fn CFStringCreateWithBytes(alloc: CFTypeRef, bytes: *const u8, len: CFIndex, encoding: u32, external: u8) -> CFTypeRef;
    fn CFStringGetLength(string: CFTypeRef) -> CFIndex;
    fn CFStringGetCharacterAtIndex(string: CFTypeRef, index: CFIndex) -> UniChar;
    fn CFStringCreateWithSubstring(alloc: CFTypeRef, string: CFTypeRef, range: CFRange) -> CFTypeRef;
    fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
    fn CFStringGetCString(string: CFTypeRef, buffer: *mut c_char, size: CFIndex, encoding: u32) -> u8;
    fn CFURLGetString(url: CFTypeRef) -> CFTypeRef;
    fn CFURLCreateFromFileSystemRepresentation(alloc: CFTypeRef, buffer: *const u8, len: CFIndex, is_dir: u8) -> CFTypeRef;
    fn CFBundleCreate(alloc: CFTypeRef, url: CFTypeRef) -> CFTypeRef;
    fn CFBundleGetIdentifier(bundle: CFTypeRef) -> CFTypeRef;
    fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFRunLoopGetCurrent() -> CFTypeRef;
    fn CFRunLoopAddSource(run_loop: CFTypeRef, source: CFTypeRef, mode: CFTypeRef);
    fn CFRunLoopRemoveSource(run_loop: CFTypeRef, source: CFTypeRef, mode: CFTypeRef);
    fn CFRunLoopRunInMode(mode: CFTypeRef, seconds: f64, return_after_source_handled: u8) -> i32;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSessionCopyCurrentDictionary() -> CFTypeRef;
}

extern "C" {
    fn proc_pidpath(pid: i32, buffer: *mut c_void, size: u32) -> i32;
}

/// An owned CoreFoundation reference (released on drop).
struct Owned(CFTypeRef);

impl Owned {
    /// Take ownership of a Create/Copy result; `None` for null.
    fn new(ptr: CFTypeRef) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    /// Retain a Get-rule reference.
    fn retain(ptr: CFTypeRef) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a valid, non-null CF object borrowed under the Get rule.
        Some(Self(unsafe { CFRetain(ptr) }))
    }

    fn type_id(&self) -> CFTypeID {
        // SAFETY: self.0 is a valid CF object we own.
        unsafe { CFGetTypeID(self.0) }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: we own exactly one reference to a non-null CF object.
        unsafe { CFRelease(self.0) }
    }
}

fn cfstring(text: &str) -> Option<Owned> {
    let len = CFIndex::try_from(text.len()).ok()?;
    // SAFETY: the bytes are valid UTF-8 of `len` bytes; the result is owned (Create rule).
    Owned::new(unsafe { CFStringCreateWithBytes(std::ptr::null(), text.as_ptr(), len, kCFStringEncodingUTF8, 0) })
}

/// Copy a CFString into a Rust string. `ptr` is borrowed. A value longer than
/// [`MAX_ATTRIBUTE_UNITS`] is cut to that prefix (never split inside a surrogate pair) rather than
/// dropped, so a long document still yields its beginning.
fn string_from(ptr: CFTypeRef) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: ptr is a valid CF object; type checked before use.
    unsafe {
        if CFGetTypeID(ptr) != CFStringGetTypeID() {
            return None;
        }
        let length = CFStringGetLength(ptr);
        if length > MAX_ATTRIBUTE_UNITS {
            let mut cut = MAX_ATTRIBUTE_UNITS;
            if (0xD800..0xDC00).contains(&CFStringGetCharacterAtIndex(ptr, cut - 1)) {
                cut -= 1;
            }
            // Create rule: the prefix is owned and released when `prefix` drops.
            let prefix = Owned::new(CFStringCreateWithSubstring(std::ptr::null(), ptr, CFRange { location: 0, length: cut }))?;
            return string_from(prefix.0);
        }
        let size = CFStringGetMaximumSizeForEncoding(length, kCFStringEncodingUTF8).saturating_add(1);
        if size <= 0 {
            return None;
        }
        let mut buffer = vec![0u8; usize::try_from(size).ok()?];
        if CFStringGetCString(ptr, buffer.as_mut_ptr().cast(), size, kCFStringEncodingUTF8) == 0 {
            return None;
        }
        let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
        buffer.truncate(end);
        String::from_utf8(buffer).ok()
    }
}

/// Interned attribute names, created once per sampler.
struct Names(HashMap<&'static str, Owned>);

impl Names {
    fn new() -> Self {
        let mut map = HashMap::new();
        for name in [
            "AXRole", "AXSubrole", "AXValue", "AXTitle", "AXDescription", "AXHidden", "AXChildren",
            "AXVisibleChildren", "AXFocusedApplication", "AXFocusedWindow", "AXDocument",
            "AXPlaceholderValue", "AXIdentifier", "AXDOMIdentifier", "AXFocusedWindowChanged",
            "AXMainWindowChanged", "AXTitleChanged", "AXValueChanged", "CGSSessionScreenIsLocked",
            "kCGSSessionOnConsoleKey",
        ] {
            if let Some(s) = cfstring(name) {
                map.insert(name, s);
            }
        }
        Self(map)
    }

    fn get(&self, name: &str) -> CFTypeRef {
        self.0.get(name).map_or(std::ptr::null(), |o| o.0)
    }
}

thread_local! {
    static NAMES: Names = Names::new();
}

fn name(n: &str) -> CFTypeRef {
    NAMES.with(|names| names.get(n))
}

/// An AXUIElement with the pid it belongs to.
pub struct AxElement {
    element: Owned,
    pid: i32,
}

impl Clone for AxElement {
    fn clone(&self) -> Self {
        // SAFETY: element is a valid owned AXUIElement; retaining yields a second owned reference.
        Self { element: Owned(unsafe { CFRetain(self.element.0) }), pid: self.pid }
    }
}

impl AxElement {
    fn copy(&self, attribute: &str) -> Option<Owned> {
        let key = name(attribute);
        if key.is_null() {
            return None;
        }
        let mut value: CFTypeRef = std::ptr::null();
        // SAFETY: valid element and attribute; on success `value` is owned (Copy rule).
        let status = unsafe { AXUIElementCopyAttributeValue(self.element.0, key, &mut value) };
        if status != kAXErrorSuccess {
            return None;
        }
        Owned::new(value)
    }

    fn string(&self, attribute: &str) -> Option<String> {
        let value = self.copy(attribute)?;
        string_from(value.0)
    }

    fn boolean(&self, attribute: &str) -> bool {
        self.copy(attribute).is_some_and(|v| {
            // SAFETY: type checked before reading the boolean.
            v.type_id() == unsafe { CFBooleanGetTypeID() } && unsafe { CFBooleanGetValue(v.0) } != 0
        })
    }

    fn element(&self, attribute: &str) -> Option<AxElement> {
        let value = self.copy(attribute)?;
        // SAFETY: type id comparison only.
        if value.type_id() != unsafe { AXUIElementGetTypeID() } {
            return None;
        }
        let mut pid = 0;
        // SAFETY: value is a valid AXUIElement.
        if unsafe { AXUIElementGetPid(value.0, &mut pid) } != kAXErrorSuccess {
            return None;
        }
        Some(AxElement { element: value, pid })
    }

    fn url_or_string(&self, attribute: &str) -> Option<String> {
        let value = self.copy(attribute)?;
        // SAFETY: type checked; CFURLGetString follows the Get rule (borrowed).
        if value.type_id() == unsafe { CFURLGetTypeID() } {
            return string_from(unsafe { CFURLGetString(value.0) });
        }
        string_from(value.0)
    }

    fn application(pid: i32) -> Option<AxElement> {
        // SAFETY: creates an owned element for the pid.
        let element = Owned::new(unsafe { AXUIElementCreateApplication(pid) })?;
        // SAFETY: valid element.
        unsafe { AXUIElementSetMessagingTimeout(element.0, MESSAGING_TIMEOUT) };
        Some(AxElement { element, pid })
    }
}

impl AxNode for AxElement {
    fn role(&self) -> Role {
        let role = self.string("AXRole").unwrap_or_default();
        let subrole = self.string("AXSubrole");
        let hidden = self.boolean("AXHidden");
        let hints = SECRET_HINT_ATTRIBUTES
            .iter()
            .filter(|_| reads_secret_hints(&role))
            .filter_map(|attribute| self.string(attribute));
        classify_role(&role, subrole.as_deref(), hidden, hints)
    }

    fn value_text(&self, role: Role) -> Option<String> {
        if role == Role::SecureTextField {
            return None;
        }
        // AXValue → AXTitle → AXDescription, as ShogunAI's axcache.
        self.string("AXValue")
            .filter(|v| !v.trim().is_empty())
            .or_else(|| self.string("AXTitle").filter(|v| !v.trim().is_empty()))
            .or_else(|| self.string("AXDescription").filter(|v| !v.trim().is_empty()))
    }

    fn children(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for attribute in ["AXVisibleChildren", "AXChildren"] {
            let key = name(attribute);
            let mut values: CFTypeRef = std::ptr::null();
            // SAFETY: valid element/attribute; on success `values` is an owned CFArray.
            let status = unsafe { AXUIElementCopyAttributeValues(self.element.0, key, 0, 300, &mut values) };
            let Some(array) = (status == kAXErrorSuccess).then(|| Owned::new(values)).flatten() else { continue };
            // SAFETY: type check, then borrowed reads of each element (retained below).
            if array.type_id() != unsafe { CFArrayGetTypeID() } {
                continue;
            }
            let count = unsafe { CFArrayGetCount(array.0) };
            for index in 0..count {
                let child = unsafe { CFArrayGetValueAtIndex(array.0, index) };
                let Some(child) = Owned::retain(child) else { continue };
                if child.type_id() != unsafe { AXUIElementGetTypeID() } {
                    continue;
                }
                let mut pid = 0;
                // Never follow an element into another process (e.g. an embedded password sheet).
                if unsafe { AXUIElementGetPid(child.0, &mut pid) } != kAXErrorSuccess || pid != self.pid {
                    continue;
                }
                out.push(AxElement { element: child, pid });
            }
            break;
        }
        out
    }
}

static EVENT: AtomicBool = AtomicBool::new(false);

extern "C" fn on_event(_observer: CFTypeRef, _element: CFTypeRef, _notification: CFTypeRef, _refcon: *mut c_void) {
    EVENT.store(true, Ordering::Relaxed);
}

/// The macOS sampler.
pub struct MacSampler {
    system: Owned,
    /// Bundle ids by `.app` path. Keyed by path, never by pid: a pid can be reused by another
    /// process, and the path is re-read from the live process on every lookup.
    bundles: HashMap<String, Option<String>>,
    observer: Option<(i32, Owned)>,
}

impl MacSampler {
    /// `None` when the system-wide element cannot be created.
    pub fn new() -> Option<Self> {
        // SAFETY: creates an owned system-wide element.
        let system = Owned::new(unsafe { AXUIElementCreateSystemWide() })?;
        // SAFETY: valid element.
        unsafe { AXUIElementSetMessagingTimeout(system.0, MESSAGING_TIMEOUT) };
        Some(Self { system, bundles: HashMap::new(), observer: None })
    }

    /// Whether this process may use Accessibility (without prompting).
    pub fn is_trusted() -> bool {
        // SAFETY: no arguments.
        unsafe { AXIsProcessTrusted() != 0 }
    }

    fn bundle_id(&mut self, pid: i32) -> Option<String> {
        let app_path = app_path_of(pid)?;
        if let Some(cached) = self.bundles.get(&app_path) {
            return cached.clone();
        }
        let id = bundle_id_at(&app_path);
        if self.bundles.len() >= 256 {
            self.bundles.clear();
        }
        self.bundles.insert(app_path, id.clone());
        id
    }

    fn focused_window(&self, pid: i32) -> Option<AxElement> {
        AxElement::application(pid)?.element("AXFocusedWindow")
    }

    fn observe(&mut self, pid: i32) {
        if self.observer.as_ref().is_some_and(|(p, _)| *p == pid) {
            return;
        }
        // SAFETY: run-loop source removal for the observer we own.
        if let Some((_, old)) = self.observer.take() {
            unsafe {
                CFRunLoopRemoveSource(CFRunLoopGetCurrent(), AXObserverGetRunLoopSource(old.0), kCFRunLoopDefaultMode);
            }
        }
        let mut observer: CFTypeRef = std::ptr::null();
        // SAFETY: creates an owned observer with a static callback.
        if unsafe { AXObserverCreate(pid, on_event, &mut observer) } != kAXErrorSuccess {
            return;
        }
        let Some(observer) = Owned::new(observer) else { return };
        let Some(app) = AxElement::application(pid) else { return };
        for notification in ["AXFocusedWindowChanged", "AXMainWindowChanged", "AXTitleChanged", "AXValueChanged"] {
            // SAFETY: valid observer, element and notification name.
            unsafe { AXObserverAddNotification(observer.0, app.element.0, name(notification), std::ptr::null_mut()) };
        }
        // SAFETY: the source belongs to `observer`, which outlives its registration.
        unsafe {
            CFRunLoopAddSource(CFRunLoopGetCurrent(), AXObserverGetRunLoopSource(observer.0), kCFRunLoopDefaultMode);
        }
        self.observer = Some((pid, observer));
    }
}

/// The `.app` enclosing the live process's executable (read from the kernel on every call).
fn app_path_of(pid: i32) -> Option<String> {
    let mut buffer = vec![0u8; 4096];
    // SAFETY: buffer is writable for its length.
    let len = unsafe { proc_pidpath(pid, buffer.as_mut_ptr().cast(), 4096) };
    let len = usize::try_from(len).ok().filter(|l| *l > 0)?;
    buffer.truncate(len);
    let path = String::from_utf8(buffer).ok()?;
    let end = path.find(".app/Contents/")? + 4;
    Some(path[..end].to_string())
}

/// The bundle id of the `.app` at `app_path`.
fn bundle_id_at(app_path: &str) -> Option<String> {
    let bytes = app_path.as_bytes();
    // SAFETY: valid UTF-8 path bytes; results follow the Create rule except the identifier (Get).
    unsafe {
        let url = Owned::new(CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            bytes.as_ptr(),
            CFIndex::try_from(bytes.len()).ok()?,
            1,
        ))?;
        let bundle = Owned::new(CFBundleCreate(std::ptr::null(), url.0))?;
        string_from(CFBundleGetIdentifier(bundle.0))
    }
}

impl Sampler for MacSampler {
    fn trusted(&mut self) -> bool {
        Self::is_trusted()
    }

    fn locked(&mut self) -> bool {
        // SAFETY: owned dictionary (Copy rule); values are borrowed and type checked.
        let Some(dict) = Owned::new(unsafe { CGSessionCopyCurrentDictionary() }) else { return true };
        let flag = |key: &str| unsafe {
            let value = CFDictionaryGetValue(dict.0, name(key));
            !value.is_null() && CFGetTypeID(value) == CFBooleanGetTypeID() && CFBooleanGetValue(value) != 0
        };
        flag("CGSSessionScreenIsLocked") || !flag("kCGSSessionOnConsoleKey")
    }

    fn frontmost(&mut self) -> Option<Frontmost> {
        let system = AxElement { element: Owned::retain(self.system.0)?, pid: 0 };
        let app = system.element("AXFocusedApplication")?;
        let pid = app.pid;
        let bundle_id = self.bundle_id(pid)?;
        Some(Frontmost { pid, bundle_id })
    }

    fn window(&mut self, pid: i32) -> Option<WindowMeta> {
        self.observe(pid);
        let window = self.focused_window(pid)?;
        Some(WindowMeta {
            title: window.string("AXTitle"),
            document: window.url_or_string("AXDocument"),
            website: None,
            standard: window.string("AXSubrole").as_deref() == Some("AXStandardWindow"),
        })
    }

    fn read(&mut self, pid: i32, budget: Duration) -> Option<String> {
        let window = self.focused_window(pid)?;
        let deadline = Instant::now() + budget;
        let result = walk(&window, Limits::default(), || Instant::now() >= deadline);
        (!result.text.trim().is_empty()).then_some(result.text)
    }

    fn wait(&mut self, timeout: Duration) -> bool {
        // SAFETY: runs the current thread's run loop (where the observer source is registered).
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, timeout.as_secs_f64(), 0) };
        EVENT.swap(false, Ordering::Relaxed)
    }
}
