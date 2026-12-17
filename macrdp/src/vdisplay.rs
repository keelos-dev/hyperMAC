//! The Mac's display takes the client's shape ("fit", settings.rs). A Mac without a monitor
//! has one display of the system's own, 1920×1080 and no other mode (measured on a Mac mini
//! M4, 2026-12-05), so a 16:10 client (a MacBook) shows bars. With "fit" on, a login puts a
//! virtual display in its place, of the size the client asks for at the login (`shape`: even
//! numbers, between `LEAST` and `MOST`). It was 1920×1080 or 1920×1200, whichever was nearer the
//! client's shape, until 2026-12-08 (user: the client says the resolution, kRDPclient gets a
//! setting for it). What a client has to do is in docs/client-resolution.md.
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
    fn CGDisplayIsAsleep(display: u32) -> u32;
    fn CGDisplayIsBuiltin(display: u32) -> u32;
}

/// The smallest and the largest display a fit makes (points; the virtual display is not HiDPI).
/// The largest is what kRDPclient says it decodes (keelOS::Video caps, 3840×2160).
const LEAST: (u32, u32) = (800, 600);
const MOST: (u32, u32) = (3840, 2160);
/// What a client that names no size gets.
const PLAIN: (u32, u32) = (1920, 1080);
/// What the system's display of a Mac without a monitor says it is: 'unkn', 'virt'.
const NO_MONITOR: (u32, u32) = (0x756e_6b6e, 0x7669_7274);
/// What ours says it is: 'ke', 'mr'.
const OURS: (u32, u32) = (0x6b65, 0x6d72);

/// The display made for a client that asks for `want`: that size, within `LEAST`..`MOST`, in
/// even numbers (H.264 wants them, and so does RDP of a desktop's width).
fn shape(want: (u32, u32)) -> (u32, u32) {
    if want.0 == 0 || want.1 == 0 {
        return PLAIN;
    }
    (want.0.clamp(LEAST.0, MOST.0) & !1, want.1.clamp(LEAST.1, MOST.1) & !1)
}

/// The panel of a MacBook.
pub fn builtin(id: u32) -> bool {
    unsafe { CGDisplayIsBuiltin(id) != 0 }
}

/// Does a login get a virtual display where there is no monitor? With "fit" on; and with the
/// lid shut on a MacBook that stays awake then (lid.rs), which has no picture otherwise.
pub fn wanted(state: &std::path::Path) -> bool {
    crate::settings::fit(state) || crate::lid::shut()
}

/// The displays online, without a MacBook's own under a shut lid (lid.rs).
fn online() -> Vec<u32> {
    let mut ids = [0u32; 16];
    let mut n = 0u32;
    if unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) } != 0 {
        return Vec::new();
    }
    let shut = crate::lid::shut();
    ids[..(n as usize).min(ids.len())].iter().copied().filter(|id| !(shut && builtin(*id))).collect()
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

fn asleep() -> bool {
    unsafe { CGDisplayIsAsleep(CGMainDisplayID()) != 0 }
}

fn wait(until: Duration, done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + until;
    while !done() {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

fn run(program: &str, args: &[&str]) {
    use std::process::{Command, Stdio};
    if let Err(e) = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status() {
        warn!("{program}: {e}");
    }
}

/// Wake the display and wait until it is awake. Before the virtual display is made or changes
/// size: a display that changed size ASLEEP and was woken after gave no picture to anybody who
/// reads the screen (ScreenCaptureKit here, and macOS Screen Sharing beside it), awake or not,
/// until it slept and woke once more (user 2026-12-08: a black window for 16 minutes; measured
/// the day after, 2 of 2 asleep and 0 of 2 awake). The window server finishes such a wake in a
/// millisecond and tells nobody.
pub fn wake() {
    if !asleep() {
        return;
    }
    // User activity wakes it, and "no display sleep" goes with it for 20 s, until the session
    // holds its own (display.rs: after the login's first picture is asked for). Activity alone,
    // for a second, was not enough: the moment it lapsed powerd asked for the display to go
    // off again ("Time to turn off display"), the session's hold a second later did not take
    // that back, and 10 s on the display slept under the session, which ended ("the system
    // stopped the capture", user 2026-12-09: the first login of the day came up, then dropped
    // and connected again).
    {
        use std::process::{Command, Stdio};
        match Command::new("/usr/bin/caffeinate")
            .args(["-d", "-u", "-t", "20"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut c) => {
                std::thread::spawn(move || {
                    let _ = c.wait();
                });
            }
            Err(e) => warn!("caffeinate: {e}"),
        }
    }
    if wait(Duration::from_secs(5), || !asleep()) {
        // (the wake goes on a little after the display says it is awake)
        std::thread::sleep(Duration::from_millis(300));
        info!("the display was asleep: woken");
    } else {
        warn!("the display was asleep and did not wake");
    }
}

/// The display gives no picture (capture.rs: a capture that started and got no frame): put it
/// to sleep and wake it, which is what brought the picture back each time it was measured
/// (see `wake`). Nothing changes size in between.
pub fn sleep_and_wake() {
    run("/usr/bin/pmset", &["displaysleepnow"]);
    if !wait(Duration::from_secs(5), asleep) {
        warn!("the display did not go to sleep");
    }
    std::thread::sleep(Duration::from_millis(500));
    wake();
}

/// A CGVirtualDisplay; the display is there for as long as this object is.
struct Virtual(Retained<AnyObject>);
// only ever touched under HELD's lock
unsafe impl Send for Virtual {}

impl Virtual {
    fn new() -> Option<Self> {
        let descriptor = AnyClass::get(c"CGVirtualDisplayDescriptor")?;
        let display = AnyClass::get(c"CGVirtualDisplay")?;
        let (max_w, max_h) = MOST;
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
            if fit_wakes() {
                wake();
            }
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
            if fit_wakes() {
                wake();
            }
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

/// The lid was shut under a session on the MacBook's own display, of `size` (capture.rs): where
/// the session goes on. A virtual display of that size, or the monitor that is connected. None:
/// neither came.
pub fn off_the_panel(size: (u32, u32)) -> Option<(Option<Hold>, Screen)> {
    // (more than once: the window server is taking the panel out at this moment)
    for _ in 0..3 {
        if let Some((hold, screen)) = fit(size) {
            return Some((Some(hold), screen));
        }
        if let Some(screen) = main_screen().filter(|s| !builtin(s.id) && kind(s.id) != NO_MONITOR) {
            return Some((None, screen));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    None
}

/// Is `id` the virtual display made here?
pub fn ours(id: u32) -> bool {
    kind(id) == OURS
}

/// The lid was opened under sessions on the virtual display `id` (capture.rs): it goes, for all
/// of them, and the panel is the main display again. With both there the desktop had two
/// displays, the main one the panel: the session showed the other, and its pointer, which goes
/// by the main display's points, was beside what it showed (user 2026-12-17). None: the panel
/// (or a monitor) did not come.
pub fn back_to_the_panel(id: u32) -> Option<Screen> {
    {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        if held.display.as_ref().is_some_and(|(v, _)| v.id() == id) {
            held.display = None;
            info!(id, "the lid was opened: the virtual display is released");
        }
    }
    let real = |s: Screen| s.id != id && !ours(s.id) && kind(s.id) != NO_MONITOR;
    let screen = settled(real).or_else(|| settled(real))?;
    wake();
    // (its size once it is awake)
    screen_now(screen.id)
}

/// MACRDP_FIT_WAKE=0: the size changes on a sleeping display as it did before (to see the
/// capture's own way out of it, capture.rs).
fn fit_wakes() -> bool {
    std::env::var("MACRDP_FIT_WAKE").as_deref() != Ok("0")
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
    fn the_size_the_client_asks_for() {
        assert_eq!(shape((1920, 1080)), (1920, 1080));
        assert_eq!(shape((1920, 1200)), (1920, 1200));
        assert_eq!(shape((2560, 1440)), (2560, 1440));
        assert_eq!(shape((1440, 900)), (1440, 900));
        // odd numbers go down to even ones (a client's window)
        assert_eq!(shape((1521, 905)), (1520, 904));
        // within what is made
        assert_eq!(shape((320, 200)), (800, 600));
        assert_eq!(shape((8192, 8192)), (3840, 2160));
        assert_eq!(shape((5120, 1440)), (3840, 1440));
        assert_eq!(shape((0, 0)), (1920, 1080));
    }
}
