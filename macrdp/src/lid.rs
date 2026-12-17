//! "Stay awake with the lid shut" (settings.rs `lid_awake`; user, 2026-12-17). A MacBook goes to
//! sleep when its lid is shut, whatever holds idle sleep off (`caffeinate` does not help), and
//! nobody can connect to it any more.
//!
//! The kernel's power management has a switch for just that: kPMSetClamshellSleepState, of the
//! root domain's user client (IOKit/pwr_mgt/IOPMLibDefs.h). It takes no administrator (called
//! as a plain user on macOS 27.2: accepted), unlike `pmset disablesleep`, which also turns every
//! other sleep off and outlasts a restart of the Mac. powerd uses the same switch, so it is
//! looked at each second and set again when the lid would put the Mac to sleep after all.
//! While the lid IS shut, idle sleep is held off too: the display is off then, and the Mac
//! would go to sleep a few minutes later.
//!
//! The switch stays as it is when this process ends, until the Mac restarts. `MARK` in the
//! state folder says that it was set from here:
//! - the service ends with the lid open: it is put back (`leaving`);
//! - with the lid shut it is left: putting it back puts the Mac to sleep at once, and a restart
//!   of the service (an update, done remotely) would be the last thing anybody did there;
//! - the setting turned off, or the service uninstalled: it is put back, lid shut or not.
//!
//! With the lid shut and no monitor there is no screen to show, so a login then gets the
//! virtual display of "fit" whether that is on or not (vdisplay.rs `wanted`).
//!
//! MACRDP_LID=open|shut (development): what the lid is said to be, on a Mac without one.

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use objc2_foundation::NSString;
use tracing::{debug, info, warn};

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(port: u32, matching: *mut c_void) -> u32;
    fn IORegistryEntryCreateCFProperty(entry: u32, key: *const c_void, allocator: *const c_void, options: u32) -> *const c_void;
    fn IOObjectRelease(object: u32) -> i32;
    fn IOPMFindPowerManagement(port: u32) -> u32;
    fn IOConnectCallScalarMethod(
        connect: u32,
        selector: u32,
        input: *const u64,
        inputs: u32,
        output: *mut u64,
        outputs: *mut u32,
    ) -> i32;
    fn IOPMAssertionCreateWithName(kind: *const c_void, level: u32, name: *const c_void, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(b: *const c_void) -> u8;
}

/// IOPMLibDefs.h
const SET_CLAMSHELL_SLEEP_STATE: u32 = 12;
/// In the state folder while the kernel's switch is set from here.
const MARK: &str = "lid-awake";

/// The setting is on and the lid is shut, as of the last look (a second ago at most).
static SHUT: AtomicBool = AtomicBool::new(false);
/// The state folder, in the service.
static STATE: OnceLock<PathBuf> = OnceLock::new();

/// The service is ending: the watch does nothing any more. Held while it works, so that it
/// does not set again what `leaving` put back.
static ENDING: Mutex<bool> = Mutex::new(false);

/// A yes or no of the root domain's. None: it has no such property.
fn property(key: &str) -> Option<bool> {
    const ROOT: &CStr = c"IOPMrootDomain";
    let key = NSString::from_str(key);
    unsafe {
        // (the matching dictionary is used up by the call)
        let service = IOServiceGetMatchingService(0, IOServiceMatching(ROOT.as_ptr()));
        if service == 0 {
            return None;
        }
        let value = IORegistryEntryCreateCFProperty(service, (&raw const *key).cast(), std::ptr::null(), 0);
        IOObjectRelease(service);
        if value.is_null() {
            return None;
        }
        let yes = (CFGetTypeID(value) == CFBooleanGetTypeID()).then(|| CFBooleanGetValue(value) != 0);
        CFRelease(value);
        yes
    }
}

/// Is the lid shut? None: this Mac has no lid.
fn lid() -> Option<bool> {
    match std::env::var("MACRDP_LID").as_deref() {
        Ok("shut") => Some(true),
        Ok("open") => Some(false),
        _ => property("AppleClamshellState"),
    }
}

/// A MacBook: the settings page has the switch only there.
pub fn has_lid() -> bool {
    lid().is_some()
}

/// The setting is on and the lid is shut: the built-in display shows nothing.
pub fn shut() -> bool {
    SHUT.load(Ordering::Relaxed)
}

/// The same, looked at now: the system takes the built-in display away as the lid shuts, up to
/// a second before the watch sees it (capture.rs).
pub fn shut_now() -> bool {
    let yes = STATE.get().is_some_and(|s| crate::settings::lid_awake(s)) && lid() == Some(true);
    if yes {
        SHUT.store(true, Ordering::Relaxed);
    }
    yes
}

/// This Mac has a lid, and it is open at this moment.
pub fn open_now() -> bool {
    lid() == Some(false)
}

/// The kernel's switch: `awake` = a shut lid does not put the Mac to sleep.
fn set(awake: bool) -> Result<(), i32> {
    // (one connection, kept: nothing says that the switch outlives the one it was set through)
    static CONNECT: OnceLock<u32> = OnceLock::new();
    let connect = *CONNECT.get_or_init(|| unsafe { IOPMFindPowerManagement(0) });
    if connect == 0 {
        return Err(-1);
    }
    let input = u64::from(awake);
    let r = unsafe {
        IOConnectCallScalarMethod(connect, SET_CLAMSHELL_SLEEP_STATE, &input, 1, std::ptr::null_mut(), std::ptr::null_mut())
    };
    if r == 0 { Ok(()) } else { Err(r) }
}

/// The Mac sleeps with a shut lid again, if it was this program that stopped it.
fn put_back(state: &Path) {
    let mark = state.join(MARK);
    if !mark.exists() {
        return;
    }
    match set(false) {
        Ok(()) => {
            let _ = std::fs::remove_file(mark);
            info!("lid: a shut lid puts this Mac to sleep again");
        }
        Err(e) => warn!("lid: the system's lid setting could not be put back ({e:#x})"),
    }
}

/// Idle sleep held off, for as long as this lives.
struct Awake(u32);

impl Awake {
    fn new() -> Option<Self> {
        let (kind, name) = (NSString::from_str("PreventUserIdleSystemSleep"), NSString::from_str("hyperMAC: awake with the lid shut"));
        let mut id = 0;
        // 255: kIOPMAssertionLevelOn
        let r = unsafe { IOPMAssertionCreateWithName((&raw const *kind).cast(), 255, (&raw const *name).cast(), &mut id) };
        if r != 0 {
            warn!("lid: idle sleep could not be held off ({r:#x})");
        }
        (r == 0).then_some(Awake(id))
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        unsafe { IOPMAssertionRelease(self.0) };
    }
}

/// The service's watch over the setting and the lid.
pub fn start(state: &Path) {
    let _ = STATE.set(state.to_path_buf());
    if !has_lid() {
        return;
    }
    let state = state.to_path_buf();
    let run = move || {
        let mut on = false;
        let mut was_shut = None;
        let mut _awake: Option<Awake> = None;
        let mut again = 0u32;
        loop {
            let ending = ENDING.lock().unwrap_or_else(|e| e.into_inner());
            if *ending {
                return;
            }
            let want = crate::settings::lid_awake(&state);
            let is_shut = lid() == Some(true);
            if want && (!on || property("AppleClamshellCausesSleep") == Some(true)) {
                // (the mark first: a switch that is set without one is never put back)
                let _ = std::fs::write(state.join(MARK), b"");
                match set(true) {
                    Ok(()) if !on => info!(shut = is_shut, "lid: this Mac stays awake with the lid shut"),
                    Ok(()) => {
                        again += 1;
                        debug!(again, "lid: set again");
                        if again == 5 {
                            warn!("lid: the system keeps saying that a shut lid puts this Mac to sleep");
                        }
                    }
                    Err(e) if !on => warn!("lid: the system did not take the setting ({e:#x}): a shut lid puts this Mac to sleep"),
                    Err(_) => {}
                }
                on = true;
            } else if want {
                again = 0;
            } else {
                // (also what an earlier run left)
                put_back(&state);
                on = false;
            }
            let shut = want && is_shut;
            if was_shut != Some(shut) {
                if shut || was_shut.is_some() {
                    info!(shut, "lid");
                }
                was_shut = Some(shut);
                SHUT.store(shut, Ordering::Relaxed);
                _awake = if shut { Awake::new() } else { None };
            }
            drop(ending);
            std::thread::sleep(Duration::from_secs(1));
        }
    };
    if let Err(e) = std::thread::Builder::new().name("lid".into()).spawn(run) {
        warn!("lid: {e}");
    }
}

/// The service is ending (shutdown.rs). Lid shut: the Mac is kept awake for the minute in
/// which the service comes back, if it does.
pub fn leaving() {
    let Some(state) = STATE.get() else { return };
    *ENDING.lock().unwrap_or_else(|e| e.into_inner()) = true;
    if !shut() {
        return put_back(state);
    }
    info!("lid: shut, so this Mac is left awake");
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut c = Command::new("/usr/bin/caffeinate");
    c.args(["-i", "-t", "60"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // (a session of its own: launchd ends what is left of the service's)
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = c.spawn();
}

/// The service was uninstalled.
pub fn uninstalled(state: &Path) {
    put_back(state);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The root domain is found and read, and a property it does not have is None.
    #[test]
    fn the_root_domain_answers() {
        assert_eq!(property("IOSleepSupported"), Some(true));
        assert_eq!(property("NoSuchPropertyHere"), None);
    }

    /// Nothing is put back that was not set from here, and what was is put back once.
    #[test]
    fn only_what_was_set_here_is_put_back() {
        let dir = std::env::temp_dir().join(format!("hypermac-lid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        put_back(&dir);
        assert!(!dir.join(MARK).exists());
        std::fs::write(dir.join(MARK), b"").unwrap();
        put_back(&dir);
        assert!(!dir.join(MARK).exists(), "the system refused the call");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
