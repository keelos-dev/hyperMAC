//! What a larger program adds to macRDP. macRDP by itself serves this Mac's own desktop;
//! hyperMAC (the root crate) registers an `Extension` and with it its virtual machines become
//! further desktops of the same service: a login may name one, the web face lists them, the
//! window gets a second tab. Without an extension none of that is there.
//!
//! The extension is set once, first thing in the program (`crate::run`), and never changes.

use std::path::Path;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex, OnceLock};

use ironrdp_server::{RdpServerDisplay, RdpServerInputHandler};
use objc2_app_kit::NSStackView;

/// The other desktop a connection logged in to (its name); None: this Mac's own desktop.
pub type Slot = Arc<Mutex<Option<String>>>;

/// One connection's parts, handed to the extension so that it can put its own desktops beside
/// this Mac's (`Extension::session`).
pub struct Session {
    /// set by the login (`Extension::login`), before the first picture is asked for
    pub slot: Slot,
    /// this Mac's keyboard and mouse
    pub input: crate::input::Input,
    /// this Mac's screen
    pub display: crate::display::Display,
    /// the counter of the client's redraw requests
    pub refresh: Arc<AtomicU32>,
    /// keelOS::Video of this connection, when it is on
    pub video: Option<crate::video::Video>,
    /// RDPSND of this connection, when it is on
    pub sound: Option<crate::sound::Sound>,
}

pub trait Extension: Send + Sync + 'static {
    // ---- the service ---------------------------------------------------------------------

    /// A subcommand of its own (`argv` without the program's name). None: not one of its.
    fn command(&self, _argv: &[String]) -> Option<anyhow::Result<()>> {
        None
    }

    /// The service starts (before anything of the remote desktop is looked at: this runs even
    /// when the remote desktop is not set up or switched off).
    fn service_start(&self, _state: &Path) {}

    /// Does this user name mean one of the extension's desktops? None: no, it is a login to
    /// this Mac. Some(Ok(name)): that one (it takes a token as its password).
    /// Some(Err(why)): it is one, and it cannot be opened now.
    fn login(&self, _user: &str) -> Option<Result<String, &'static str>> {
        None
    }

    /// The input and the display of one connection: this Mac's (`s.input`, `s.display`), or
    /// the extension's when `s.slot` names one.
    fn session(&self, s: Session) -> (Box<dyn RdpServerInputHandler>, Box<dyn RdpServerDisplay>) {
        (Box::new(s.input), Box::new(s.display))
    }

    /// Its desktops as the web face lists them after this Mac (`/v1/vms`, web.rs).
    fn guests(&self, _rdp_port: u16) -> Vec<serde_json::Value> {
        Vec::new()
    }

    /// The web face was asked to do `action` ("start", "resume", "stop", ...: keel's words) to
    /// the desktop `uuid` of [`Self::guests`]. None: no desktop of the extension's.
    /// Some(Err(why)): it is one, and that is not done (now, or at all).
    fn guest_power(&self, _state: &Path, _uuid: &str, _action: &str) -> Option<Result<(), String>> {
        None
    }

    /// Its log files, for "Send Logs…" (report.rs): what each is called there, and its path.
    fn logs(&self) -> Vec<(String, std::path::PathBuf)> {
        Vec::new()
    }

    // ---- the window (all on the main thread) ---------------------------------------------

    /// The title of its tab beside "Host" on the main page. None: no tabs at all.
    fn tab(&self) -> Option<&'static str> {
        None
    }

    /// Fill that tab.
    fn tab_page(&self, _root: &NSStackView, _width: f64) {}

    /// Everything that tab shows that can change behind the window's back (compared every
    /// two seconds: a change re-renders).
    fn tab_snapshot(&self) -> String {
        String::new()
    }

    /// The window's two-second timer, whatever the window shows.
    fn tick(&self) {}

    /// A window of the extension's (`ui::own_window`) was closed by the user.
    fn window_closed(&self) {}

    /// The main window closes: close the extension's own windows too.
    fn close_windows(&self) {}

    /// Can the service be of use without this Mac's own desktop (and so without the two
    /// privacy grants)? Some(label): the first-run page offers that under this label, and the
    /// Host tab has the switch for it.
    fn without_host(&self) -> Option<&'static str> {
        None
    }
}

static EXT: OnceLock<Box<dyn Extension>> = OnceLock::new();

/// Called once by `crate::run`.
pub(crate) fn set(ext: Box<dyn Extension>) {
    let _ = EXT.set(ext);
}

pub fn get() -> Option<&'static dyn Extension> {
    EXT.get().map(|e| &**e)
}

/// A boxed handler as a handler (IronRDP's builder takes the type, not the box).
pub(crate) struct BoxedInput(pub Box<dyn RdpServerInputHandler>);

impl RdpServerInputHandler for BoxedInput {
    fn keyboard(&mut self, ev: ironrdp_server::KeyboardEvent) {
        self.0.keyboard(ev)
    }

    fn mouse(&mut self, ev: ironrdp_server::MouseEvent) {
        self.0.mouse(ev)
    }
}

/// The connection's display, and the size the client has to be told once the picture starts:
/// with "fit" on the client's own size is negotiated (lib.rs), and a display that is another
/// size than that (the Mac's is within limits or held by another session, a VM's is the guest's) says so
/// with a resize before its first picture.
pub(crate) struct BoxedDisplay(pub Box<dyn RdpServerDisplay>, pub Option<ironrdp_server::DesktopSize>);

struct ResizeFirst(Option<ironrdp_server::DesktopSize>, Box<dyn ironrdp_server::RdpServerDisplayUpdates>);
// IronRDP's trait object says nothing of Send, async_trait wants the future to be: every
// display's updates in this program are Send (channels and a child process), and a connection
// lives on one thread with its own runtime (lib.rs).
unsafe impl Send for ResizeFirst {}

#[async_trait::async_trait]
impl ironrdp_server::RdpServerDisplayUpdates for ResizeFirst {
    async fn next_update(&mut self) -> ironrdp_server::ServerResult<Option<ironrdp_server::DisplayUpdate>> {
        match self.0.take() {
            Some(size) => Ok(Some(ironrdp_server::DisplayUpdate::Resize(size))),
            None => self.1.next_update().await,
        }
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for BoxedDisplay {
    async fn size(&mut self) -> ironrdp_server::DesktopSize {
        self.0.size().await
    }

    async fn request_initial_size(&mut self, client_size: ironrdp_server::DesktopSize) -> ironrdp_server::DesktopSize {
        let size = self.0.request_initial_size(client_size).await;
        // (asked again after that resize, with the display's size: nothing more to tell)
        self.1 = (size != client_size).then_some(size);
        size
    }

    async fn updates(&mut self) -> ironrdp_server::ServerResult<Box<dyn ironrdp_server::RdpServerDisplayUpdates>> {
        let updates = self.0.updates().await?;
        Ok(match self.1.take() {
            Some(size) => {
                tracing::info!(?size, "the client asked for another size: resized to the display's");
                Box::new(ResizeFirst(Some(size), updates))
            }
            None => updates,
        })
    }

    fn request_layout(&mut self, layout: ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout) {
        self.0.request_layout(layout)
    }

    async fn monitor_count(&mut self) -> u32 {
        self.0.monitor_count().await
    }
}
