//! Where typing goes on this Mac, for a client whose keyboard is on its screen (kRDPclient on
//! a phone; user 2026-11-21: "点鼠标让输入框 focus 时…通知 iOS 客户端弹键盘", VS Code first).
//! The client asks with keelOS::Video FOCUS; this then watches the focused element through
//! the Accessibility API (the permission the input already has) and says TEXT_FOCUS when a
//! text field gets the focus or loses it, and after each click that leaves one focused (a
//! click into the field that has it already moves no focus, and is the one the user makes).
//!
//! Electron apps (VS Code) keep their accessibility tree off until asked: the front app is
//! told `AXManualAccessibility` once, which their Chromium answers by building it. What has no
//! text element (a terminal drawn by itself, a game) says nothing: the client's own keyboard
//! button stays the way there.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use objc2_core_foundation::CFString;
use tracing::{debug, info};

use crate::video::Video;

/// Left clicks made on this Mac by a client (input.rs, at the button's release).
static CLICKS: AtomicU64 = AtomicU64::new(0);
/// The last one's place (desktop points) and whether the cursor was the I-beam.
static LAST_CLICK: std::sync::Mutex<((u16, u16), bool)> = std::sync::Mutex::new(((0, 0), false));

pub fn clicked(at: (u16, u16), ibeam: bool) {
    *LAST_CLICK.lock().unwrap() = (at, ibeam);
    CLICKS.fetch_add(1, Ordering::Relaxed);
}

/// What the focused element is.
enum Seen {
    /// A text element, typing goes to this caret.
    Text(Caret),
    /// Something else.
    Other,
    /// The app does not say (Chrome keeps its web pages out of the Accessibility API unless
    /// it was started for a screen reader; setting AXEnhancedUserInterface from here does not
    /// reach it on macOS 27, tried 2026-11-21): the cursor at a click says (user: "I-beam
    /// guess"): the I-beam is taken for a text field, at the click's place.
    Blind,
}

/// How often the focus is looked at.
const EVERY: Duration = Duration::from_millis(150);
/// After a click, how long the app gets to move its focus before it is looked at.
const AFTER_CLICK: Duration = Duration::from_millis(120);
/// After another app came to the front, how long before its focus is told: its window's
/// picture reaches the client later than the Accessibility API says where the focus is, and
/// the keyboard and the zoom came before the picture had changed (user, 2026-11-21:
/// "切换vscode时，画面还没变化到vscode，键盘和放大先切换了").
const AFTER_SWITCH: Duration = Duration::from_millis(400);

/// Watches for this connection until `done`, while its client asks (FOCUS) and it shows this
/// Mac (a VM's session, `slot` set, has its guest's focus, not this Mac's).
pub fn watch(video: Video, slot: crate::ext::Slot, done: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new().name("text-focus".into()).spawn(move || {
        let mut said: Option<bool> = None; // None: not watching
        // where the caret was last said to be (a move of a line or more is said again)
        let mut caret_said: Option<Caret> = None;
        let mut clicks = CLICKS.load(Ordering::Relaxed);
        let mut click_at: Option<Instant> = None;
        let mut told = Told::default();
        // the front app when last looked at, and since when it is
        let mut front = 0i32;
        let mut switched: Option<Instant> = None;
        while !done.load(Ordering::Relaxed) {
            std::thread::sleep(EVERY);
            if !video.wants_focus() || slot.lock().unwrap().is_some() {
                said = None;
                continue;
            }
            let now = CLICKS.load(Ordering::Relaxed);
            if now != clicks {
                clicks = now;
                click_at = Some(Instant::now());
            }
            let after_click = click_at.is_some_and(|at| at.elapsed() >= AFTER_CLICK);
            if click_at.is_some() && !after_click {
                continue;
            }
            let seen = focused_text(&mut told);
            if told.front() != front {
                front = told.front();
                // (not when watching starts: nothing is told then anyway)
                switched = said.is_some().then(Instant::now);
            }
            if switched.is_some_and(|at| at.elapsed() < AFTER_SWITCH) {
                // the click stays to be seen once the wait is over
                continue;
            }
            switched = None;
            let caret = match seen {
                Seen::Text(caret) => Some(caret),
                Seen::Other => None,
                Seen::Blind if after_click => {
                    let ((x, y), ibeam) = *LAST_CLICK.lock().unwrap();
                    debug!(x, y, ibeam, "text focus not seen: the cursor at the click says");
                    ibeam.then_some(Caret { x: i32::from(x), y: i32::from(y) - 9, w: 1, h: 18 })
                }
                // (between clicks, where nothing is seen, nothing changes)
                Seen::Blind => continue,
            };
            let editable = caret.is_some();
            match (said, caret) {
                // the state when the client asked: it is not told (its keyboard is as the user left it)
                (None, _) => caret_said = caret,
                // a text field now, or clicked into again
                (Some(was), Some(caret)) if !was || after_click => {
                    video.text_focus(crate::video::FocusKind::Entered, caret);
                    caret_said = Some(caret);
                }
                // typing in it: the caret went to another line, or along the line by much
                (Some(true), Some(caret)) if caret_said.is_none_or(|c| c.moved_from(&caret)) => {
                    video.text_focus(crate::video::FocusKind::Moved, caret);
                    caret_said = Some(caret);
                }
                // out of one: the keyboard goes (only then: a keyboard opened by hand for
                // what has no text element stays)
                (Some(true), None) => {
                    video.text_focus(crate::video::FocusKind::Left, Caret::default());
                    caret_said = None;
                }
                _ => {}
            }
            if said.is_none() || said != Some(editable) || after_click {
                debug!(editable, after_click, "text focus");
            }
            said = Some(editable);
            click_at = None;
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("text-focus thread: {e}");
    }
}

/// Where typing goes, in desktop points (the session's pixels: the primary display at point
/// size, as the Accessibility API measures too): the caret's line when the app says it,
/// else the text element's frame. 0 0 0 0: not known.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Caret {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Caret {
    /// Far enough from `other` to tell the client: another line, or a fifth of a screen along.
    fn moved_from(&self, other: &Caret) -> bool {
        (self.y - other.y).abs() >= self.h.max(other.h).max(8) || (self.x - other.x).abs() >= 300
    }
}

/// The apps already asked for their accessibility tree (by pid), and the front one's pid.
#[derive(Default)]
struct Told(std::collections::HashSet<i32>, i32);

impl Told {
    fn front(&self) -> i32 {
        self.1
    }
}

/// The focused element takes text: a text field or area, a combo box's field, a search field
/// (a web page's inputs and VS Code's editor, a hidden textarea, are these too).
fn focused_text(told: &mut Told) -> Seen {
    // SAFETY: AX calls on owned references, each released once (`Owned`).
    unsafe {
        let system = Owned(ax::AXUIElementCreateSystemWide());
        if system.0.is_null() {
            return Seen::Other;
        }
        // a busy app makes the calls wait: not for long
        ax::AXUIElementSetMessagingTimeout(system.0, 0.3);
        // the system-wide element may not answer (kAXErrorCannotComplete, seen from a
        // terminal's child): then the app of the frontmost window
        let app = match attribute(system.0, "AXFocusedApplication") {
            Some(app) => app,
            None => match front_pid() {
                Some(pid) => Owned(ax::AXUIElementCreateApplication(pid)),
                None => return Seen::Other,
            },
        };
        if app.0.is_null() {
            return Seen::Other;
        }
        ax::AXUIElementSetMessagingTimeout(app.0, 0.3);
        let mut pid = 0i32;
        if ax::AXUIElementGetPid(app.0, &mut pid) == 0 {
            told.1 = pid;
        }
        if pid != 0 && told.0.insert(pid) {
            // Electron's switch (Chromium's own is AXEnhancedUserInterface, which also slows
            // window animations): the others answer "not supported", which is fine
            let key = CFString::from_str("AXManualAccessibility");
            let err = ax::AXUIElementSetAttributeValue(app.0, cf(&key), ax::kCFBooleanTrue);
            if err == 0 {
                info!(pid, "the front app builds its accessibility tree now (Electron)");
            }
        }
        let Some(focused) = attribute(app.0, "AXFocusedUIElement") else { return Seen::Blind };
        let Some(role) = attribute(focused.0, "AXRole") else { return Seen::Blind };
        let role = (*role.0.cast::<CFString>()).to_string();
        match role.as_str() {
            "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField" => Seen::Text(caret(focused.0).unwrap_or_default()),
            // a page whose inside is not told
            "AXWebArea" => Seen::Blind,
            _ => Seen::Other,
        }
    }
}

/// The caret's line in a text element: the bounds of the selection (an empty one at the
/// caret has its line's height), else the element's own frame. VS Code's editor is a small
/// hidden textarea kept at the caret, so its frame is the caret's place too.
unsafe fn caret(element: *const c_void) -> Option<Caret> {
    let rect = |r: ax::CGRect| Caret { x: r.x as i32, y: r.y as i32, w: r.w as i32, h: r.h as i32 };
    // SAFETY: the element is live; the values copied are released (`Owned`).
    unsafe {
        if let Some(range) = attribute(element, "AXSelectedTextRange") {
            let key = CFString::from_str("AXBoundsForRange");
            let mut value: *const c_void = std::ptr::null();
            if ax::AXUIElementCopyParameterizedAttributeValue(element, cf(&key), range.0, &mut value) == 0 && !value.is_null() {
                let value = Owned(value);
                let mut r = ax::CGRect::default();
                if ax::AXValueGetValue(value.0, ax::CG_RECT, (&mut r as *mut ax::CGRect).cast()) != 0 && r.h > 0.0 {
                    return Some(rect(r));
                }
            }
        }
        let mut r = ax::CGRect::default();
        let position = attribute(element, "AXPosition")?;
        let size = attribute(element, "AXSize")?;
        if ax::AXValueGetValue(position.0, ax::CG_POINT, (&mut r.x as *mut f64).cast()) == 0
            || ax::AXValueGetValue(size.0, ax::CG_SIZE, (&mut r.w as *mut f64).cast()) == 0
        {
            return None;
        }
        // a large text area without the caret's bounds: its first line (the client takes a
        // line's height of its own)
        if r.h > 60.0 {
            r.h = 0.0;
        }
        Some(rect(r))
    }
}

/// The process of the frontmost normal window (layer 0) on screen.
fn front_pid() -> Option<i32> {
    // SAFETY: the list is ours to release; what is got from it is not.
    unsafe {
        // kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements
        let list = Owned(ax::CGWindowListCopyWindowInfo(1 | 16, 0));
        if list.0.is_null() {
            return None;
        }
        let number = |dict: *const c_void, key: *const c_void| -> Option<i32> {
            let n = ax::CFDictionaryGetValue(dict, key);
            let mut v = 0i32;
            // kCFNumberSInt32Type
            (!n.is_null() && ax::CFNumberGetValue(n, 3, (&mut v as *mut i32).cast()) != 0).then_some(v)
        };
        (0..ax::CFArrayGetCount(list.0)).find_map(|i| {
            let dict = ax::CFArrayGetValueAtIndex(list.0, i);
            (number(dict, ax::kCGWindowLayer) == Some(0)).then(|| number(dict, ax::kCGWindowOwnerPID)).flatten()
        })
    }
}

/// An element's attribute, as an owned CF object.
unsafe fn attribute(element: *const c_void, name: &str) -> Option<Owned> {
    let key = CFString::from_str(name);
    let mut value: *const c_void = std::ptr::null();
    // SAFETY: the caller's element is live; the value is ours to release.
    let err = unsafe { ax::AXUIElementCopyAttributeValue(element, cf(&key), &mut value) };
    (err == 0 && !value.is_null()).then_some(Owned(value))
}

fn cf(s: &CFString) -> *const c_void {
    (s as *const CFString).cast()
}

/// A CF object released when dropped.
struct Owned(*const c_void);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: made or copied by a Create/Copy call, released once here.
            unsafe { ax::CFRelease(self.0) }
        }
    }
}

mod ax {
    use std::ffi::c_void;
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        pub fn AXUIElementCreateSystemWide() -> *const c_void;
        pub fn AXUIElementCreateApplication(pid: i32) -> *const c_void;
        pub fn AXUIElementCopyAttributeValue(element: *const c_void, attribute: *const c_void, value: *mut *const c_void) -> i32;
        pub fn AXUIElementSetAttributeValue(element: *const c_void, attribute: *const c_void, value: *const c_void) -> i32;
        pub fn AXUIElementGetPid(element: *const c_void, pid: *mut i32) -> i32;
        pub fn AXUIElementSetMessagingTimeout(element: *const c_void, seconds: f32) -> i32;
        pub fn AXUIElementCopyParameterizedAttributeValue(
            element: *const c_void,
            attribute: *const c_void,
            parameter: *const c_void,
            value: *mut *const c_void,
        ) -> i32;
        pub fn AXValueGetValue(value: *const c_void, kind: u32, out: *mut c_void) -> u8;
    }
    /// kAXValueCGPointType, kAXValueCGSizeType, kAXValueCGRectType
    pub const CG_POINT: u32 = 1;
    pub const CG_SIZE: u32 = 2;
    pub const CG_RECT: u32 = 3;
    #[repr(C)]
    #[derive(Default)]
    pub struct CGRect {
        pub x: f64,
        pub y: f64,
        pub w: f64,
        pub h: f64,
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub static kCFBooleanTrue: *const c_void;
        pub fn CFRelease(cf: *const c_void);
        pub fn CFArrayGetCount(array: *const c_void) -> isize;
        pub fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        pub fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        pub fn CFNumberGetValue(number: *const c_void, kind: isize, value: *mut c_void) -> u8;
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub static kCGWindowLayer: *const c_void;
        pub static kCGWindowOwnerPID: *const c_void;
        pub fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *const c_void;
    }
}

#[cfg(test)]
mod tests {
    /// On a Mac with the permission: `cargo test --release focus -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn the_front_app_and_its_focus() {
        let mut told = super::Told::default();
        for _ in 0..3 {
            let seen = match super::focused_text(&mut told) {
                super::Seen::Text(caret) => format!("text {caret:?}"),
                super::Seen::Other => "other".to_owned(),
                super::Seen::Blind => "not seen".to_owned(),
            };
            println!("front pid {:?}, focus {seen}, I-beam now {}", super::front_pid(), crate::cursor::ibeam());
            std::thread::sleep(std::time::Duration::from_millis(700));
        }
    }
}
