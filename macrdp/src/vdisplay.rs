//! The Mac's display takes the client's shape ("fit", settings.rs). A Mac without a monitor
//! has one display of the system's own, 1920×1080 and no other mode (measured on a Mac mini
//! M4, 2026-12-05), so a 16:10 client (a MacBook) shows bars. With "fit" on, a login puts a
//! virtual display in its place: 1920×1080 or 1920×1200, whichever aspect ratio is nearer the
//! client's. Two sizes and no more for now (user, 2026-12-05): `FITS`.
//!
//! CGVirtualDisplay is CoreGraphics' own class but not in its headers (the programs that add
//! displays to a Mac use it); it is reached by name, and a system without it leaves the display
//! as it is. Measured the same day: the virtual display takes the place of the system's (one
//! display online, ours the main one), and when it is released the system's comes back under
//! a NEW display id. So the virtual display stays for the life of the service once made, and a
//! later login only changes its size; and nothing keeps a display id across connections
//! (`main_screen`).
//!
//! Only on a Mac without a monitor: with a real display online nothing is made, and one made
//! earlier is released.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::msg_send;
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSArray, NSString};
use tracing::{info, warn};

use crate::capture::Screen;

#[repr(C)]
#[derive(Clone, Copy)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> Rect;
    fn CGGetOnlineDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayVendorNumber(display: u32) -> u32;
    fn CGDisplayModelNumber(display: u32) -> u32;
}

/// The sizes a fit chooses from (points; the virtual display is not HiDPI).
const FITS: [(u32, u32); 2] = [(1920, 1080), (1920, 1200)];
/// What the system's display of a Mac without a monitor says it is: 'unkn', 'virt'.
const NO_MONITOR: (u32, u32) = (0x756e_6b6e, 0x7669_7274);
/// What ours says it is: 'ke', 'mr'.
const OURS: (u32, u32) = (0x6b65, 0x6d72);

/// The one of `FITS` whose aspect ratio is nearest `want`'s.
fn shape(want: (u32, u32)) -> (u32, u32) {
    if want.0 == 0 || want.1 == 0 {
        return FITS[0];
    }
    let off = |(w, h): (u32, u32)| (f64::from(w) / f64::from(h) / (f64::from(want.0) / f64::from(want.1))).ln().abs();
    FITS.into_iter().min_by(|a, b| off(*a).total_cmp(&off(*b))).unwrap_or(FITS[0])
}

fn online() -> Vec<u32> {
    let mut ids = [0u32; 16];
    let mut n = 0u32;
    if unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) } != 0 {
        return Vec::new();
    }
    ids[..(n as usize).min(ids.len())].to_vec()
}

fn kind(id: u32) -> (u32, u32) {
    unsafe { (CGDisplayVendorNumber(id), CGDisplayModelNumber(id)) }
}

/// The main display as it is at this moment. Asked at each connection: the id the service
/// saw when it started is another display's once a virtual display came or went.
pub fn main_screen() -> Option<Screen> {
    let id = unsafe { CGMainDisplayID() };
    let b = unsafe { CGDisplayBounds(id) };
    (id != 0 && b.w >= 1.0 && b.h >= 1.0).then_some(Screen { id, width: b.w as u32, height: b.h as u32 })
}

/// Display `id` as it is at this moment: its size changes under a session when the user picks
/// another resolution in System Settings. None: no such display (any more).
pub fn screen_now(id: u32) -> Option<Screen> {
    if id == 0 {
        return None;
    }
    let b = unsafe { CGDisplayBounds(id) };
    (b.w >= 1.0 && b.h >= 1.0).then_some(Screen { id, width: b.w as u32, height: b.h as u32 })
}

/// Wait until the main display is one `ok` accepts (the window server takes a second or two
/// to put a display in or take it out).
fn settled(ok: impl Fn(Screen) -> bool) -> Option<Screen> {
    let until = Instant::now() + Duration::from_secs(4);
    loop {
        match main_screen() {
            Some(s) if ok(s) => return Some(s),
            _ if Instant::now() >= until => return None,
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// A CGVirtualDisplay; the display is there for as long as this object is.
struct Virtual(Retained<AnyObject>);
// only ever touched under HELD's lock
unsafe impl Send for Virtual {}

impl Virtual {
    fn new() -> Option<Self> {
        let descriptor = AnyClass::get(c"CGVirtualDisplayDescriptor")?;
        let display = AnyClass::get(c"CGVirtualDisplay")?;
        let (max_w, max_h) = FITS.iter().fold((0, 0), |m, s| (m.0.max(s.0), m.1.max(s.1)));
        unsafe {
            let d: Retained<AnyObject> = msg_send![descriptor, new];
            let _: () = msg_send![&*d, setName: &*NSString::from_str("hyperMAC")];
            let _: () = msg_send![&*d, setMaxPixelsWide: max_w];
            let _: () = msg_send![&*d, setMaxPixelsHigh: max_h];
            // a 24" 16:10 panel: about 94 points to the inch, which nothing here depends on
            let _: () = msg_send![&*d, setSizeInMillimeters: CGSize { width: 518.0, height: 324.0 }];
            let _: () = msg_send![&*d, setVendorID: OURS.0];
            let _: () = msg_send![&*d, setProductID: OURS.1];
            let _: () = msg_send![&*d, setSerialNum: 1u32];
            let queue = DispatchQueue::new("hypermac.vdisplay", None);
            let _: () = msg_send![&*d, setQueue: &*queue];
            let v: Option<Retained<AnyObject>> = msg_send![msg_send![display, alloc], initWithDescriptor: &*d];
            v.map(Virtual)
        }
    }

    /// One mode, `size`: the display is that size.
    fn set(&self, size: (u32, u32)) -> bool {
        let (Some(settings), Some(mode)) = (AnyClass::get(c"CGVirtualDisplaySettings"), AnyClass::get(c"CGVirtualDisplayMode")) else {
            return false;
        };
        unsafe {
            let m: Option<Retained<AnyObject>> = msg_send![
                msg_send![mode, alloc],
                initWithWidth: size.0 as usize,
                height: size.1 as usize,
                refreshRate: 60.0f64
            ];
            let Some(m) = m else { return false };
            let s: Retained<AnyObject> = msg_send![settings, new];
            let _: () = msg_send![&*s, setHiDPI: 0u32];
            let _: () = msg_send![&*s, setModes: &*NSArray::from_retained_slice(&[m])];
            msg_send![&*self.0, applySettings: &*s]
        }
    }

    fn id(&self) -> u32 {
        unsafe { msg_send![&*self.0, displayID] }
    }
}

struct Held {
    display: Option<(Virtual, (u32, u32))>,
    /// the sessions on it: its size does not change under one of them
    sessions: usize,
}
static HELD: Mutex<Held> = Mutex::new(Held { display: None, sessions: 0 });

/// One session's claim on the virtual display.
pub struct Hold(());

impl Drop for Hold {
    fn drop(&mut self) {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        held.sessions = held.sessions.saturating_sub(1);
    }
}

/// Fit the display to a client of `want`: the screen the session then has, and its claim on
/// it. None: nothing was done (a real monitor is there, or the system has no virtual
/// displays) and the main display is what it is.
pub fn fit(want: (u32, u32)) -> Option<(Hold, Screen)> {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let size = shape(want);
    let mine = held.display.as_ref().map(|(v, _)| v.id());
    info!(client = ?want, ?size, has = ?held.display.as_ref().map(|(_, s)| *s), sessions = held.sessions, "fit: asked");
    // a display that is neither the system's stand-in nor ours: somebody plugged a monitor in
    if online().into_iter().any(|id| Some(id) != mine && kind(id) != NO_MONITOR) {
        if held.sessions == 0 && held.display.take().is_some() {
            info!("fit: a monitor is connected, the virtual display is released");
        }
        return None;
    }
    match &held.display {
        Some((_, has)) if *has == size || held.sessions > 0 => {}
        Some((v, _)) => {
            if !v.set(size) {
                warn!(?size, "fit: the virtual display did not take the size");
                return None;
            }
            info!(?size, client = ?want, "fit: the virtual display changed size");
            held.display.as_mut().expect("just matched").1 = size;
        }
        None => {
            let Some(v) = Virtual::new() else {
                warn!("fit: this system makes no virtual display");
                return None;
            };
            if !v.set(size) {
                warn!(?size, "fit: the virtual display did not take the size");
                return None;
            }
            info!(id = v.id(), ?size, client = ?want, "fit: a virtual display in place of the Mac's own");
            held.display = Some((v, size));
        }
    }
    let (v, size) = held.display.as_ref().expect("made above");
    let (id, size) = (v.id(), *size);
    let Some(screen) = settled(|s| s.id == id && (s.width, s.height) == size) else {
        warn!(id, ?size, now = ?main_screen(), "fit: the virtual display did not become the main one");
        if held.sessions == 0 {
            held.display = None;
        }
        return None;
    };
    held.sessions += 1;
    Some((Hold(()), screen))
}

/// What `fit` will make of a client that asks for `want`, without doing it: the size the
/// session is negotiated at (lib.rs; asked before the login is known to be good, so nothing
/// is made here). The main display's as it is where `fit` leaves it alone.
pub fn choose(want: (u32, u32)) -> (u32, u32) {
    let held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let mine = held.display.as_ref().map(|(v, _)| v.id());
    let as_it_is = || main_screen().map_or(want, |s| (s.width, s.height));
    if online().into_iter().any(|id| Some(id) != mine && kind(id) != NO_MONITOR) {
        return as_it_is();
    }
    match &held.display {
        Some((_, has)) if held.sessions > 0 => *has,
        _ => shape(want),
    }
}

/// "fit" is off: a virtual display left from when it was on goes, once no session is on it,
/// and the Mac's own display comes back (under a new id; this waits for it).
pub fn unfit() {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if held.sessions > 0 {
        return;
    }
    if let Some((v, _)) = held.display.take() {
        let id = v.id();
        drop(v);
        info!("fit is off: the virtual display is released");
        if settled(|s| s.id != id).is_none() {
            warn!("the Mac's own display did not come back yet");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shape;

    #[test]
    fn the_nearer_of_the_two() {
        // a 13" MacBook Air: 1440×900 points, 2560×1600 pixels
        assert_eq!(shape((1440, 900)), (1920, 1200));
        assert_eq!(shape((2560, 1600)), (1920, 1200));
        assert_eq!(shape((1920, 1080)), (1920, 1080));
        assert_eq!(shape((2560, 1440)), (1920, 1080));
        assert_eq!(shape((1366, 768)), (1920, 1080));
        // 3:2 and 4:3 are nearer 16:10; an ultrawide is nearer 16:9
        assert_eq!(shape((1500, 1000)), (1920, 1200));
        assert_eq!(shape((1024, 768)), (1920, 1200));
        assert_eq!(shape((3440, 1440)), (1920, 1080));
        // windows between the two
        assert_eq!(shape((1700, 1000)), (1920, 1080));
        assert_eq!(shape((1650, 1000)), (1920, 1200));
        assert_eq!(shape((0, 0)), (1920, 1080));
    }
}
