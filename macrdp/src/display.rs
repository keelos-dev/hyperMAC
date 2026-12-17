//! The RDP display: the Mac's primary screen, full frames from capture.rs; IronRDP's
//! encoder keeps its own framebuffer and sends only what changed (RemoteFX or bitmaps).

use async_trait::async_trait;
use ironrdp_server::{DesktopSize, DisplayUpdate, RdpServerDisplay, RdpServerDisplayUpdates, ServerResult};
use tracing::warn;

use crate::capture::{self, Screen};

pub struct Display {
    screen: Screen,
    /// keelOS::Video channel for this connection, when offered (video.rs): the capture sends
    /// the picture as H.264 through it instead of as bitmaps while the client runs a stream.
    video: Option<crate::video::Video>,
    /// RDPSND of this connection (sound.rs); the capture's audio output feeds it.
    sound: Option<crate::sound::Sound>,
    /// "mute the Mac while remote" (tap.rs), independent of the sound switch
    mute: crate::tap::MuteSwitch,
    /// "fit" (vdisplay.rs): the display takes the client's shape at the login
    fit: bool,
    /// this session's claim on the virtual display: its size stays while the session lasts
    hold: Option<crate::vdisplay::Hold>,
    /// the capture moved the session to another display (the lid was shut, capture.rs)
    moved: capture::Moved,
}

impl Display {
    /// The session's display as it is now.
    fn look(&mut self) {
        if let Some((hold, screen)) = self.moved.lock().unwrap_or_else(|e| e.into_inner()).take() {
            self.hold = hold;
            self.screen = screen;
        }
        if let Some(now) = crate::vdisplay::screen_now(self.screen.id) {
            self.screen = now;
        }
    }

    pub fn new(
        screen: Screen,
        video: Option<crate::video::Video>,
        sound: Option<crate::sound::Sound>,
        mute: crate::tap::MuteSwitch,
    ) -> Self {
        Self { screen, video, sound, mute, fit: false, hold: None, moved: Default::default() }
    }

    pub fn fit(mut self, on: bool) -> Self {
        self.fit = on;
        self
    }
}

#[async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        // (asked again after a resize: the display's size by now, capture.rs)
        self.look();
        DesktopSize {
            width: self.screen.width.min(u32::from(u16::MAX)) as u16,
            height: self.screen.height.min(u32::from(u16::MAX)) as u16,
        }
    }

    /// The client's size, before the first picture. With "fit" on, a Mac without a monitor
    /// gets a virtual display of the client's shape (vdisplay.rs) and the session has that.
    /// A client that does not take a size from the server (no desktop resize flag) is not
    /// asked, and gets the display as it is.
    async fn request_initial_size(&mut self, client_size: DesktopSize) -> DesktopSize {
        // (id 0: no display of this Mac behind this session, lib.rs)
        if self.fit && self.hold.is_none() && self.screen.id != 0 {
            let want = (u32::from(client_size.width), u32::from(client_size.height));
            match tokio::task::spawn_blocking(move || crate::vdisplay::fit(want)).await {
                Ok(Some((hold, screen))) => {
                    self.hold = Some(hold);
                    self.screen = screen;
                }
                Ok(None) => {}
                Err(e) => warn!("fit: {e}"),
            }
        }
        self.size().await
    }

    async fn updates(&mut self) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        // A capture that fails to start (permission revoked, display gone) ends the
        // session instead of erroring the server: the channel closes, next_update
        // returns None.
        self.look();
        let rx = match capture::start(self.screen, self.video.clone(), self.sound.clone(), self.mute.clone(), self.moved.clone()) {
            Ok(rx) => rx,
            Err(e) => {
                warn!("capture: {e:#}");
                let (_tx, rx) = tokio::sync::mpsc::channel(1);
                rx
            }
        };
        // Injected input is not "user activity" to macOS: after displaysleep (10 min by
        // default) the display went dark under a live session (black frames, 2026-11-09).
        // caffeinate -d holds a PreventUserIdleDisplaySleep assertion while this session
        // lasts, -u declares activity now (wakes a display that already slept).
        let awake = std::process::Command::new("/usr/bin/caffeinate")
            .args(["-d", "-u"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| warn!("caffeinate: {e} (the display may sleep under the session)"))
            .ok();
        // the pointer as the client's own (cursor.rs); the capture leaves it out of the picture
        let cursor = Some(crate::cursor::start());
        Ok(Box::new(Updates { rx, cursor, awake }))
    }
}

struct Updates {
    rx: tokio::sync::mpsc::Receiver<DisplayUpdate>,
    /// pointer shapes (cursor.rs); None once that thread is gone
    cursor: Option<tokio::sync::mpsc::Receiver<DisplayUpdate>>,
    /// `caffeinate -d -u` for the life of the session (see updates()).
    awake: Option<std::process::Child>,
}

impl Drop for Updates {
    fn drop(&mut self) {
        if let Some(c) = &mut self.awake {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        // Dropping Updates drops rx; the capture thread sees the closed channel and stops
        // (and the cursor thread likewise).
        loop {
            let Some(cursor) = &mut self.cursor else {
                return Ok(self.rx.recv().await);
            };
            tokio::select! {
                frame = self.rx.recv() => return Ok(frame),
                shape = cursor.recv() => match shape {
                    Some(update) => return Ok(Some(update)),
                    None => self.cursor = None,
                },
            }
        }
    }
}
