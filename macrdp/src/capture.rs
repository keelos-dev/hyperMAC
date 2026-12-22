//! The Mac's screen through ScreenCaptureKit: full BGRA frames, capped at 30 fps for M0,
//! handed to the connection as DisplayUpdate::Bitmap (IronRDP's encoder does the diffing).
//!
//! M0 captures at the display's point size (the "looks like" resolution), not the Retina
//! pixel size: half the bandwidth, and 1:1 with what the client window shows. Physical
//! pixels are a later item (docs/design.md "画面").
//!
//! NOTE 2026-11-09: written on the Windows machine against the objc2 0.6 / frameworks 0.3
//! API from documentation; it has NOT been compiled yet. The first build on the Mac will
//! likely need mechanical fixes (method vs C-function spellings in objc2-core-media /
//! objc2-core-video, block signatures). The structure is the deliverable.

use std::num::{NonZeroU16, NonZeroUsize};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use block2::RcBlock;
use bytes::BytesMut;
use dispatch2::DispatchQueue;
use ironrdp_server::{BitmapUpdate, DisplayUpdate, PixelFormat};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput,
    SCStreamOutputType,
};
use tracing::{debug, info, warn};

/// Frame rate ceiling asked of ScreenCaptureKit (it only delivers frames that changed, so a
/// still screen is far below this). Default 30: over a WAN the jitter (tens of ms) is as
/// long as a 60 fps frame interval and shows as judder, and the bandwidth halves (user
/// 2026-11-09, from the office: "+20ms, 估计跑不了60"). MACRDP_FPS=60 on a LAN — the
/// media engine keeps up either way. Making this adapt to the ACK round trip is a TODO.
pub fn fps() -> i32 {
    std::env::var("MACRDP_FPS").ok().and_then(|s| s.parse().ok()).filter(|f| (1..=120).contains(f)).unwrap_or(30)
}
/// Frames in flight to a connection: a slow one drops frames instead of queueing them.
const DEPTH: usize = 2;

/// The primary display as plain data (usable across threads; the SCDisplay object itself
/// is fetched again by the capture thread).
#[derive(Clone, Copy, Debug)]
pub struct Screen {
    pub id: u32,
    pub width: u32,
    pub height: u32,
}

/// Retained ObjC objects over a thread boundary. ScreenCaptureKit's objects are
/// internally thread safe; objc2 just has no way to know that, so Retained<SCDisplay>
/// is not Send on its own.
struct SendCell<T>(T);
unsafe impl<T> Send for SendCell<T> {}

/// Fetch the shareable content and reduce it inside the completion handler (which runs
/// on a ScreenCaptureKit queue); only the reduced value crosses back.
fn with_content<T: Send + 'static>(
    f: impl Fn(&SCShareableContent) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let (tx, rx) = std::sync::mpsc::channel::<anyhow::Result<T>>();
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let r = if content.is_null() {
            let why = unsafe { error.as_ref() }
                .map(|e| unsafe { e.localizedDescription() }.to_string())
                .unwrap_or_else(|| "no shareable content".into());
            Err(anyhow!(why))
        } else {
            f(unsafe { &*content })
        };
        let _ = tx.send(r);
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    rx.recv_timeout(Duration::from_secs(10))
        .context("ScreenCaptureKit did not answer (Screen Recording permission dialog pending?)")?
}

/// The first (primary) display.
pub fn primary() -> anyhow::Result<Screen> {
    with_content(|c| {
        let displays = unsafe { c.displays() };
        let d = displays.iter().next().context("no display")?;
        Ok(Screen {
            id: unsafe { d.displayID() },
            width: unsafe { d.width() } as u32,
            height: unsafe { d.height() } as u32,
        })
    })
}

/// settings.json: a ScreenCaptureKit stream has started here, so macOS' own question ("allow
/// hyperMAC to capture the screen and audio directly", asked at the first stream) is answered.
pub const ALLOWED: &str = "capture_allowed";

/// Start a stream of the primary display and stop it again, for that question: asked from the
/// window during setup, not in front of the first client (user 2026-12-22). Ok: it started.
pub fn ask(state: &std::path::Path) -> anyhow::Result<()> {
    let screen = primary()?;
    // (no receiver: the pictures of this stream go nowhere)
    let (tx, _) = tokio::sync::mpsc::channel(1);
    let (sound, _factory) = crate::sound::Sound::new();
    let (stream, _output) = sck_start(screen, tx, None, Some(sound), Arc::new(AtomicBool::new(false)))?;
    std::thread::sleep(Duration::from_millis(300));
    unsafe { stream.stopCaptureWithCompletionHandler(None) };
    let _ = crate::settings::set(state, ALLOWED, true);
    Ok(())
}

/// Where a capture's thread is while it calls into the system, for the log: on 2026-11-11 the
/// Mac's desktop stayed without a picture after a restart of the service (three logins, no
/// "capturing", no error, no timeout) and nothing said which call never came back. Each call
/// that leaves this process is a step; a watchdog thread says so when one lasts, and once has
/// the system's `sample` write this process's stacks to <state>/logs.
#[derive(Clone)]
struct Steps(Arc<Mutex<StepState>>);

struct StepState {
    /// the call in progress and since when; None: not in one
    now: Option<(&'static str, Instant)>,
    /// the capture's thread has ended
    over: bool,
    /// the steps done and what each took, ms (said when one was slow)
    took: Vec<(&'static str, u128)>,
}

/// A step lasting this long is said in the log (and again at 3x, 9x, ...).
const STEP_SLOW: Duration = Duration::from_secs(5);

impl Steps {
    fn new() -> Self {
        let s = Steps(Arc::new(Mutex::new(StepState { now: None, over: false, took: Vec::new() })));
        let w = s.clone();
        let _ = std::thread::Builder::new().name("capture-watch".into()).spawn(move || {
            let mut said = (None::<&'static str>, STEP_SLOW, false);
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let st = w.0.lock().unwrap();
                if st.over {
                    return;
                }
                let Some((name, since)) = st.now else {
                    said = (None, STEP_SLOW, said.2);
                    continue;
                };
                drop(st);
                if said.0 != Some(name) {
                    said = (Some(name), STEP_SLOW, said.2);
                }
                if since.elapsed() < said.1 {
                    continue;
                }
                said.1 *= 3;
                warn!(step = name, secs = since.elapsed().as_secs(), "capture: this call has not come back");
                if !said.2 {
                    said.2 = true;
                    sample_self(name);
                }
            }
        });
        s
    }

    /// Run `f` as the step `name`.
    fn step<T>(&self, name: &'static str, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        self.0.lock().unwrap().now = Some((name, t));
        let r = f();
        let mut st = self.0.lock().unwrap();
        st.now = None;
        st.took.push((name, t.elapsed().as_millis()));
        r
    }

    /// The steps so far, if any was slow: one line.
    fn report(&self) {
        let mut st = self.0.lock().unwrap();
        if st.took.iter().any(|(_, ms)| *ms >= 1000) {
            let all: Vec<String> = st.took.iter().map(|(n, ms)| format!("{n} {ms} ms")).collect();
            warn!(steps = all.join(", "), "capture: slow to start");
        }
        st.took.clear();
    }
}

impl Drop for StepsEnd {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().over = true;
    }
}

/// Ends the watchdog when the capture's thread ends, however it does.
struct StepsEnd(Steps);

/// This process's stacks, by the system's `sample`, into <state>/logs/capture-stall-<time>.txt:
/// what a person would run by hand, done while the call is still stuck.
fn sample_self(step: &str) {
    let dir = crate::state_root().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let file = dir.join(format!("capture-stall-{secs}.txt"));
    match std::process::Command::new("/usr/bin/sample")
        .arg(std::process::id().to_string())
        .args(["2", "-mayDie", "-file"])
        .arg(&file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => warn!(step, file = %file.display(), "capture: stacks of this process are being written"),
        Err(e) => warn!(step, "capture: could not run sample: {e}"),
    }
}

/// Where the capture leaves the display the session goes on with, when that is another one than
/// it began with (the lid was shut); display.rs takes it from here.
pub type Moved = Arc<Mutex<Option<(Option<crate::vdisplay::Hold>, Screen)>>>;

/// Start capturing `screen`. Frames arrive on the returned channel from ScreenCaptureKit's
/// own queue; dropping the receiver (and with it `Stop`, held by the same owner) ends the
/// capture. The capture runs on its own thread so no ObjC object crosses into the
/// connection's runtime.
pub fn start(
    screen: Screen,
    video: Option<crate::video::Video>,
    sound: Option<crate::sound::Sound>,
    mute: crate::tap::MuteSwitch,
    moved: Moved,
) -> anyhow::Result<tokio::sync::mpsc::Receiver<DisplayUpdate>> {
    let (tx, rx) = tokio::sync::mpsc::channel(DEPTH);
    std::thread::Builder::new().name("capture".into()).spawn(move || {
        if let Err(e) = run(screen, tx, video, sound, mute, moved) {
            warn!("capture: {e:#}");
        }
    })?;
    Ok(rx)
}

/// The picture's way in: ScreenCaptureKit's stream, or CoreGraphics' display stream when
/// ScreenCaptureKit does not answer (`open`).
enum Source {
    Sck(Retained<SCStream>),
    Cg(CgStream),
}

/// Threads left inside ScreenCaptureKit past SCK_WAIT. While there is one, a new capture does
/// not go in after it (it would wait the same wait, and leave a thread more).
static SCK_STUCK: AtomicUsize = AtomicUsize::new(0);

/// How long ScreenCaptureKit has to give a running stream. It takes tens of ms, two seconds
/// more for a display that has just come; the watchdog's stacks (STEP_SLOW) are written first.
const SCK_WAIT: Duration = Duration::from_secs(6);

/// Between the capture's thread and the one it sent into ScreenCaptureKit: who has the result.
enum Hand {
    Open,
    /// the capture's thread went on without it
    Left,
    /// the result is in the channel
    Done,
}

/// `work` on a thread of its own, and its result if it has one within `wait`. If not: None,
/// `stuck` counts one more until `work` does come back, the flag `work` was given says so
/// (it may stop early), and what it comes back with goes to `late` on its thread.
fn within<T: Send + 'static>(
    wait: Duration,
    stuck: &'static AtomicUsize,
    work: impl FnOnce(Arc<AtomicBool>) -> anyhow::Result<T> + Send + 'static,
    late: impl FnOnce(anyhow::Result<T>) + Send + 'static,
) -> anyhow::Result<Option<T>> {
    let off = Arc::new(AtomicBool::new(false));
    let hand = Arc::new(Mutex::new(Hand::Open));
    let (rtx, rrx) = std::sync::mpsc::channel();
    {
        let (off, hand) = (off.clone(), hand.clone());
        std::thread::Builder::new().name("capture-sck".into()).spawn(move || {
            let r = work(off);
            let mut h = hand.lock().unwrap();
            if matches!(*h, Hand::Open) {
                *h = Hand::Done;
                let _ = rtx.send(r);
                return;
            }
            drop(h);
            late(r);
            stuck.fetch_sub(1, Ordering::Relaxed);
        })?;
    }
    match rrx.recv_timeout(wait) {
        Ok(r) => Ok(Some(r?)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => bail!("the ScreenCaptureKit thread ended without a word"),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let mut h = hand.lock().unwrap();
            if matches!(*h, Hand::Done) {
                drop(h);
                return Ok(Some(rrx.recv().context("the ScreenCaptureKit thread's result")??));
            }
            *h = Hand::Left;
            off.store(true, Ordering::Relaxed);
            stuck.fetch_add(1, Ordering::Relaxed);
            Ok(None)
        }
    }
}

/// A running stream for `screen`.
///
/// 2026-12-11: coreaudiod stopped answering (its log: "StartIOThread ... Error: 0x3C", then one
/// line a minute). -[SCStream initWithFilter:configuration:delegate:] asks it for the default
/// audio device (CMAudioDeviceClockCreate, with or without capturesAudio: there is no branch
/// around the call) and stayed in that message for two minutes and more: every login ended
/// without a picture, a restart of this service changed nothing, the user restarted the Mac.
/// So ScreenCaptureKit works on a thread of its own, and when it has no stream after SCK_WAIT
/// the picture comes through CGDisplayStream instead, which goes to replayd without a call
/// into CoreAudio in this process: the same frames, no sound, no tap.
/// MACRDP_CAPTURE=cg takes that way at once (to try it).
fn open(
    screen: Screen,
    tx: &tokio::sync::mpsc::Sender<DisplayUpdate>,
    video: &Option<crate::video::Video>,
    sound: &Option<crate::sound::Sound>,
    steps: &Steps,
) -> anyhow::Result<(Source, Retained<Output>)> {
    let asked = std::env::var("MACRDP_CAPTURE").is_ok_and(|v| v == "cg");
    if asked {
        info!("MACRDP_CAPTURE=cg: the picture through CGDisplayStream");
    } else if SCK_STUCK.load(Ordering::Relaxed) > 0 {
        warn!("capture: ScreenCaptureKit still has not answered an earlier session: the picture through CGDisplayStream");
    } else {
        let (tx, video, sound) = (tx.clone(), video.clone(), sound.clone());
        let got = within(
            SCK_WAIT,
            &SCK_STUCK,
            move |off| sck_start(screen, tx, video, sound, off).map(SendCell),
            |r| match r {
                Ok(c) => {
                    unsafe { c.0 .0.stopCaptureWithCompletionHandler(None) };
                    info!("capture: ScreenCaptureKit answered after all: the next session has it again, with sound");
                }
                Err(e) => warn!("capture: ScreenCaptureKit, left behind, came back with: {e:#}"),
            },
        )?;
        if let Some(c) = got {
            return Ok((Source::Sck(c.0 .0), c.0 .1));
        }
        warn!(
            secs = SCK_WAIT.as_secs(),
            "capture: no stream from ScreenCaptureKit (coreaudiod not answering? `sudo killall coreaudiod` restarts it): \
             the picture through CGDisplayStream, without sound, for this session"
        );
    }
    let output = Output::new(tx.clone(), video.clone(), None, Arc::new(AtomicBool::new(false)));
    let rate = video.as_ref().map_or(fps(), |v| v.fps());
    let stream = steps.step("display stream", || cg_start(screen, &output, rate))?;
    steps.report();
    info!(id = screen.id, w = screen.width, h = screen.height, "capturing (CGDisplayStream)");
    Ok((Source::Cg(stream), output))
}

/// ScreenCaptureKit's stream for `screen`, started. `off`: the capture's thread no longer
/// waits for it (`open`); the output then passes nothing on.
fn sck_start(
    screen: Screen,
    tx: tokio::sync::mpsc::Sender<DisplayUpdate>,
    video: Option<crate::video::Video>,
    sound: Option<crate::sound::Sound>,
    off: Arc<AtomicBool>,
) -> anyhow::Result<(Retained<SCStream>, Retained<Output>)> {
    let steps = Steps::new();
    let _end = StepsEnd(steps.clone());
    // The SCDisplay for this capture, fetched here so the Retained object can be moved
    // to this thread in one piece.
    // (A display that has just come, vdisplay.rs, is not in ScreenCaptureKit's list at once:
    // asked again for two seconds before it counts as gone.)
    let mut tries = 0;
    let display: Retained<SCDisplay> = loop {
        let found = steps.step("shareable content", || with_content(move |c| {
            let displays = unsafe { c.displays() };
            Ok(displays.iter().find(|d| unsafe { d.displayID() } == screen.id).map(SendCell))
        }))?;
        match found {
            Some(c) => break c.0,
            None if tries < 10 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(200));
            }
            None => bail!("display gone"),
        }
    };

    let filter = steps.step("content filter", || unsafe {
        SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &NSArray::new())
    });
    let config = unsafe { SCStreamConfiguration::new() };
    steps.step("stream configuration", || unsafe {
        config.setWidth(screen.width as usize);
        config.setHeight(screen.height as usize);
        config.setPixelFormat(kCVPixelFormatType_32BGRA);
        // (60 for a client on the local network, video.rs fps(); bitmaps stay at fps(), frame())
        let rate = video.as_ref().map_or(fps(), |v| v.fps());
        config.setMinimumFrameInterval(CMTime { value: 1, timescale: rate, flags: CMTimeFlags::Valid, epoch: 0 });
        config.setQueueDepth(3);
        // the client draws the pointer itself (cursor.rs)
        config.setShowsCursor(false);
        if sound.is_some() {
            // the system mix as the second output of the same stream (sound.rs); the Screen
            // Recording grant covers "screen and system audio"
            config.setCapturesAudio(true);
            config.setSampleRate(crate::sound::RATE as isize);
            config.setChannelCount(2);
            config.setExcludesCurrentProcessAudio(true);
        }
    });
    let with_sound = sound.is_some();
    let output = Output::new(tx.clone(), video, sound, off.clone());
    let queue = DispatchQueue::new("hypermac.capture", None);
    let stream = steps.step("stream init", || unsafe {
        SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &config,
            Some(ProtocolObject::from_ref(&*output)),
        )
    });
    steps.step("add screen output", || unsafe {
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|e| anyhow!("addStreamOutput: {}", e.localizedDescription()))
    })?;
    if with_sound {
        steps.step("add audio output", || unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Audio,
                    Some(&queue),
                )
                .map_err(|e| anyhow!("addStreamOutput(audio): {}", e.localizedDescription()))
        })?;
    }
    // (the capture's thread went on without this one meanwhile: no second stream)
    if off.load(Ordering::Relaxed) {
        bail!("left behind before startCapture");
    }
    let (start_tx, start_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let block = RcBlock::new(move |error: *mut NSError| {
        let _ = start_tx.send(match unsafe { error.as_ref() } {
            Some(e) => Err(unsafe { e.localizedDescription() }.to_string()),
            None => Ok(()),
        });
    });
    steps.step("startCapture (the call)", || unsafe { stream.startCaptureWithCompletionHandler(Some(&block)) });
    let started = steps.step("startCapture (its answer)", || start_rx.recv_timeout(Duration::from_secs(10)));
    steps.report();
    started.context("startCapture did not answer")?.map_err(|e| anyhow!("startCapture: {e}"))?;
    info!(id = screen.id, w = screen.width, h = screen.height, "capturing");
    Ok((stream, output))
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayStreamCreateWithDispatchQueue(
        display: u32,
        width: usize,
        height: usize,
        pixel_format: i32,
        properties: *const c_void,
        queue: *const c_void,
        handler: &block2::DynBlock<dyn Fn(i32, u64, *mut c_void, *mut c_void)>,
    ) -> *mut c_void;
    fn CGDisplayStreamStart(stream: *mut c_void) -> i32;
    fn CGDisplayStreamStop(stream: *mut c_void) -> i32;
    static kCGDisplayStreamShowCursor: *const c_void;
    static kCGDisplayStreamMinimumFrameTime: *const c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferCreateWithIOSurface(
        allocator: *const c_void,
        surface: *mut c_void,
        attributes: *const c_void,
        out: *mut *mut objc2_core_video::CVPixelBuffer,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

/// A started CGDisplayStream; stopped and released when dropped.
struct CgStream(*mut c_void);

impl Drop for CgStream {
    fn drop(&mut self) {
        unsafe {
            CGDisplayStreamStop(self.0);
            CFRelease(self.0);
        }
    }
}

/// `screen` through CoreGraphics' display stream (deprecated since macOS 14, there and working
/// on 27.2: measured before this was written), its frames to `output` like ScreenCaptureKit's.
/// Each frame is an IOSurface the stream uses again; the CVPixelBuffer made around it holds a
/// use count on it for as long as the encoder keeps the buffer (measured: 0, 1, 0).
/// (`cg_tests`, run by hand, see a bitmap and an H.264 frame come out of it.)
fn cg_start(screen: Screen, output: &Retained<Output>, rate: i32) -> anyhow::Result<CgStream> {
    let out = output.clone();
    cg_stream(screen, rate, move |pb| match pb {
        Some(pb) => {
            if let Err(e) = out.picture(pb) {
                debug!("frame: {e:#}");
            }
        }
        None => out.ivars().dead.store(true, Ordering::Relaxed),
    })
}

/// The display stream itself: each frame to `frame`, None when the system stopped the stream
/// (also after this side's own stop).
fn cg_stream(
    screen: Screen,
    rate: i32,
    frame: impl Fn(Option<&objc2_core_video::CVPixelBuffer>) + 'static,
) -> anyhow::Result<CgStream> {
    use objc2_foundation::{NSDictionary, NSNumber, NSString};
    let block = RcBlock::new(move |status: i32, _time: u64, surface: *mut c_void, _update: *mut c_void| {
        match status {
            // kCGDisplayStreamFrameStatusFrameComplete
            0 if !surface.is_null() => {
                let mut pb = std::ptr::null_mut();
                let st = unsafe { CVPixelBufferCreateWithIOSurface(std::ptr::null(), surface, std::ptr::null(), &mut pb) };
                let Some(pb) = std::ptr::NonNull::new(pb).filter(|_| st == 0) else {
                    debug!("frame: CVPixelBufferCreateWithIOSurface {st}");
                    return;
                };
                let pb = unsafe { objc2_core_foundation::CFRetained::from_raw(pb) };
                frame(Some(&pb));
            }
            // kCGDisplayStreamFrameStatusStopped
            3 => frame(None),
            _ => {}
        }
    });
    // the client draws the pointer itself (cursor.rs)
    let (cursor, frame_time) = (NSNumber::new_bool(false), NSNumber::new_f64(1.0 / f64::from(rate.max(1))));
    let keys: [&NSString; 2] = unsafe {
        [&*(kCGDisplayStreamShowCursor as *const NSString), &*(kCGDisplayStreamMinimumFrameTime as *const NSString)]
    };
    let properties = NSDictionary::from_slices(&keys, &[&*cursor, &*frame_time]);
    let queue = DispatchQueue::new("hypermac.capture.cg", None);
    let stream = unsafe {
        CGDisplayStreamCreateWithDispatchQueue(
            screen.id,
            screen.width as usize,
            screen.height as usize,
            kCVPixelFormatType_32BGRA as i32,
            Retained::as_ptr(&properties) as *const c_void,
            &*queue as *const DispatchQueue as *const c_void,
            &block,
        )
    };
    if stream.is_null() {
        bail!("CGDisplayStream: no stream for display {} (gone, or Screen Recording not allowed)", screen.id);
    }
    let stream = CgStream(stream);
    let st = unsafe { CGDisplayStreamStart(stream.0) };
    if st != 0 {
        bail!("CGDisplayStreamStart: {st}");
    }
    Ok(stream)
}

fn run(
    screen: Screen,
    tx: tokio::sync::mpsc::Sender<DisplayUpdate>,
    video: Option<crate::video::Video>,
    sound: Option<crate::sound::Sound>,
    mute: crate::tap::MuteSwitch,
    moved: Moved,
) -> anyhow::Result<()> {
    // (asked now: a display that is gone is nobody's panel)
    let panel = crate::vdisplay::builtin(screen.id);
    // (the virtual display on a MacBook: only there while the lid is shut)
    let stand_in = crate::vdisplay::ours(screen.id) && crate::lid::has_lid();
    let steps = Steps::new();
    let _end = StepsEnd(steps.clone());
    let (source, output) = open(screen, &tx, &video, &sound, &steps)?;
    // (no CoreAudio in a session on the other way in: the tap's calls go to the same coreaudiod)
    let other_way = matches!(source, Source::Cg(_));
    // (for the window's list of permissions: this one has no other way to be read)
    if !other_way && !crate::settings::get(&mute.0, ALLOWED, false) {
        let _ = crate::settings::set(&mute.0, ALLOWED, true);
    }

    // Hold the stream until the connection is done with it: the frame callback notices
    // the receiver is gone (send fails) and flips `dead`.
    // Meanwhile the CoreAudio tap (tap.rs) mutes the Mac for as long as the session lasts
    // and the app's switch says so (read again every second, so flipping it acts at once),
    // whether or not the client takes sound; ScreenCaptureKit's audio above is the fallback.
    let sound = output.ivars().sound.clone();
    let mut tap: Option<crate::tap::Tap> = None;
    let mut tap_ok = !other_way;
    let mut mute_on = mute.on();
    let mut tick = 0u32;
    let mut changed: Option<(u32, u32)> = None;
    let mut no_picture: Option<u32> = None;
    let mut lid_was_shut = crate::lid::shut();
    let began_shut = lid_was_shut;
    let mut lid_move = false;
    let mut lid_back = false;
    while !output.ivars().dead.load(std::sync::atomic::Ordering::Relaxed) {
        if tx.is_closed() {
            break;
        }
        tick = tick.wrapping_add(1);
        if tick % 5 == 0 {
            mute_on = mute.on();
        }
        // A capture that started always gets a first picture within half a second, of a still
        // screen too. None after three: the display is in the state vdisplay.rs `wake` tells
        // of (or another like it), where the client sat at a black window with nothing in this
        // log. Said here, and the display sleeps and wakes once, which brought the picture
        // back to this same stream when measured.
        if tick == 15 && !output.ivars().pictures.load(std::sync::atomic::Ordering::Relaxed) {
            warn!(id = screen.id, "capturing, but no picture from the display in 3 s: the display sleeps and wakes");
            crate::vdisplay::sleep_and_wake();
            no_picture = Some(tick);
        }
        if let Some(at) = no_picture {
            if output.ivars().pictures.load(std::sync::atomic::Ordering::Relaxed) {
                info!("the picture came back");
                no_picture = None;
            } else if tick == at + 25 {
                warn!(id = screen.id, "still no picture from the display: this session ends (the client connects again)");
                break;
            }
        }
        // The lid shut under a session on the MacBook's own display, on a Mac that stays awake
        // (lid.rs): that display shows nothing now. The session moves to the virtual display or
        // the monitor, below. (Only as it is shut: a session that began with the
        // lid shut has what there was to have.)
        if crate::lid::shut() != lid_was_shut {
            lid_was_shut = !lid_was_shut;
            if lid_was_shut && panel {
                lid_move = true;
                break;
            }
        }
        // And opened again under a session on the virtual display: back to the panel.
        if stand_in && crate::lid::open_now() && !crate::lid::shut() {
            lid_back = true;
            break;
        }
        // Another resolution picked on the Mac (System Settings > Displays) under the session:
        // this stream went on at the old size, the picture scaled into it, while the pointer
        // goes by the display's points: clicks landed beside the pointer (user 2026-12-08, a
        // macOS guest from kRDPclient). The server answers a resize by activating the
        // connection again and asking for updates() anew, at the size the display has then
        // (display.rs): this capture ends here.
        if let Some(now) = crate::vdisplay::screen_now(screen.id) {
            if (now.width, now.height) != (screen.width, screen.height) {
                // (seen twice, 200 ms apart: not a size the display passes through)
                if changed == Some((now.width, now.height)) {
                    info!(id = screen.id, w = now.width, h = now.height, "the display changed size: resize");
                    let size = ironrdp_server::DesktopSize {
                        width: now.width.min(u32::from(u16::MAX)) as u16,
                        height: now.height.min(u32::from(u16::MAX)) as u16,
                    };
                    let _ = tx.blocking_send(DisplayUpdate::Resize(size));
                    break;
                }
                changed = Some((now.width, now.height));
            } else {
                changed = None;
            }
        }
        let want = tap_ok && mute_on;
        if want && tap.is_none() {
            match steps.step("CoreAudio tap", || crate::tap::Tap::start(sound.clone())) {
                Ok(t) => {
                    if let Some(s) = &sound {
                        s.set_tapped(true);
                    }
                    tap = Some(t);
                }
                Err(e) => {
                    warn!("sound: no CoreAudio tap ({e:#}); the Mac keeps playing (ScreenCaptureKit's copy to the client)");
                    tap_ok = false;
                }
            }
        } else if !want && tap.is_some() {
            if let Some(s) = &sound {
                s.set_tapped(false);
            }
            tap = None;
        } else if tap.is_some() && sound.as_ref().is_some_and(|s| s.tap_silent()) {
            warn!(
                "sound: the tap stays silent while the Mac plays: \"System Audio Recording\" not allowed for hypermac? \
                 (System Settings → Privacy & Security → Screen & System Audio Recording). ScreenCaptureKit's copy instead"
            );
            if let Some(s) = &sound {
                s.set_tapped(false);
            }
            tap = None;
            tap_ok = false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // The system stopped the stream itself. Under a shutting lid that is the panel going away,
    // under an opened one the virtual display, which another session's capture released;
    // else it is the user's Stop Sharing, which ends every connection (`stream_did_stop`).
    if !lid_move && !lid_back && !tx.is_closed() && output.ivars().dead.load(std::sync::atomic::Ordering::SeqCst) {
        let until = std::time::Instant::now() + Duration::from_millis(1500);
        while ((panel && !began_shut) || stand_in) && !lid_move && !lid_back && std::time::Instant::now() < until {
            lid_move = panel && crate::lid::shut_now();
            lid_back = stand_in && crate::lid::open_now() && crate::vdisplay::screen_now(screen.id).is_none();
            if !lid_move && !lid_back {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if !lid_move && !lid_back && output.ivars().stopped.load(std::sync::atomic::Ordering::SeqCst) {
            warn!("the system stopped the capture (Stop Sharing?): disconnecting");
            crate::shutdown::disconnect_all();
        }
    }
    if let Some(s) = &sound {
        s.set_tapped(false);
    }
    steps.step("CoreAudio tap (closing)", || drop(tap));
    match source {
        Source::Sck(stream) => {
            let block = RcBlock::new(move |error: *mut NSError| {
                if let Some(e) = unsafe { error.as_ref() } {
                    debug!("stopCapture: {}", unsafe { e.localizedDescription() });
                }
            });
            steps.step("stopCapture (the call)", || unsafe { stream.stopCaptureWithCompletionHandler(Some(&block)) });
        }
        Source::Cg(stream) => steps.step("display stream (closing)", || drop(stream)),
    }
    steps.report();
    info!(id = screen.id, "capture stopped");
    // As with another resolution above: the resize makes the server ask for updates() anew, and
    // display.rs then has the display left in `moved`. The connection stays.
    if (lid_move || lid_back) && !tx.is_closed() {
        let to = if lid_back {
            crate::vdisplay::back_to_the_panel(screen.id).map(|s| (None, s))
        } else {
            crate::vdisplay::off_the_panel((screen.width, screen.height))
        };
        match to {
            Some((hold, to)) => {
                info!(from = screen.id, to = to.id, w = to.width, h = to.height, opened = lid_back, "the lid was shut or opened: the session goes on with another display");
                *moved.lock().unwrap_or_else(|e| e.into_inner()) = Some((hold, to));
                let size = ironrdp_server::DesktopSize {
                    width: to.width.min(u32::from(u16::MAX)) as u16,
                    height: to.height.min(u32::from(u16::MAX)) as u16,
                };
                let _ = tx.blocking_send(DisplayUpdate::Resize(size));
            }
            None => warn!(opened = lid_back, "the lid was shut or opened and no other display came: this session ends (the client connects again)"),
        }
    }
    Ok(())
}

struct Ivars {
    tx: tokio::sync::mpsc::Sender<DisplayUpdate>,
    dead: std::sync::atomic::AtomicBool,
    /// the system ended the stream, not this program (`run` finds out why)
    stopped: std::sync::atomic::AtomicBool,
    /// a picture came (the run loop's watch for a display that gives none)
    pictures: std::sync::atomic::AtomicBool,
    /// keelOS::Video of this connection: frames go to VideoToolbox instead of as bitmaps
    /// while the client runs a stream (video.rs). None: bitmaps only (mstsc).
    video: Option<crate::video::Video>,
    /// The H.264 encoder of the current stream, (encoder, stream id); made on the first
    /// frame of a stream, dropped when the stream changes or ends.
    encoder: Mutex<Option<(crate::encoder::Encoder, u32)>>,
    /// RDPSND of this connection: the stream's audio samples go here (sound.rs).
    sound: Option<crate::sound::Sound>,
    /// when the last bitmap went out (picture(): their rate is fps() whatever the capture's is)
    bitmap_at: Mutex<Option<std::time::Instant>>,
    /// this stream came too late, the session has another (`open`): nothing is passed on
    off: Arc<AtomicBool>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "HyperMacStreamOutput"]
    #[ivars = Ivars]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    // macOS ends the stream itself when the user picks "Stop Sharing" in its purple screen
    // recording indicator (user 2026-11-10: it doubles as Disconnect while the menu bar icon
    // is hidden, menubar.rs). The picture would freeze with the connection still up: `run` ends
    // every connection instead (the indicator stops all of hyperMAC's streams anyway). The
    // system also ends it when the display goes away, as a MacBook's does when the lid shuts.
    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            warn!(error = %error.localizedDescription(), "the system stopped the capture");
            // (stopped first: `run` looks at it once dead is set)
            self.ivars().stopped.store(true, std::sync::atomic::Ordering::SeqCst);
            self.ivars().dead.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(&self, _stream: &SCStream, sample_buffer: &CMSampleBuffer, kind: SCStreamOutputType) {
            if self.ivars().off.load(Ordering::Relaxed) {
                return;
            }
            if kind == SCStreamOutputType::Screen {
                if let Err(e) = self.frame(sample_buffer) {
                    debug!("frame: {e:#}");
                }
            } else if kind == SCStreamOutputType::Audio {
                if let Err(e) = self.audio(sample_buffer) {
                    debug!("audio: {e:#}");
                }
            }
        }
    }
);

impl Output {
    fn new(
        tx: tokio::sync::mpsc::Sender<DisplayUpdate>,
        video: Option<crate::video::Video>,
        sound: Option<crate::sound::Sound>,
        off: Arc<AtomicBool>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars {
            tx,
            dead: std::sync::atomic::AtomicBool::new(false),
            stopped: std::sync::atomic::AtomicBool::new(false),
            pictures: std::sync::atomic::AtomicBool::new(false),
            video,
            encoder: Mutex::new(None),
            sound,
            bitmap_at: Mutex::new(None),
            off,
        });
        unsafe { msg_send![super(this), init] }
    }

    /// One audio sample buffer (ScreenCaptureKit: Float32, 48 kHz, 2 channels, planar by
    /// default): straight to sound.rs, which cuts it into RDPSND waves.
    fn audio(&self, sb: &CMSampleBuffer) -> anyhow::Result<()> {
        let Some(sound) = &self.ivars().sound else { return Ok(()) };
        if !sound.on() {
            return Ok(()); // the client took no sound (yet): do not even copy
        }
        let fmt = unsafe { sb.format_description() }.context("audio: no format description")?;
        // CMAudioFormatDescription is CMFormatDescription (CF type with an audio media type)
        let asbd = unsafe {
            objc2_core_media::CMAudioFormatDescriptionGetStreamBasicDescription(
                &*(std::ptr::from_ref(&*fmt) as *const objc2_core_media::CMAudioFormatDescription),
            )
        };
        let asbd = unsafe { asbd.as_ref() }.context("audio: no stream description")?;
        let flags = asbd.mFormatFlags;
        if flags & objc2_core_audio_types::kAudioFormatFlagIsFloat == 0 || asbd.mBitsPerChannel != 32 {
            bail!("audio: not Float32 (flags {flags:#x}, {} bits)", asbd.mBitsPerChannel);
        }
        let planar = flags & objc2_core_audio_types::kAudioFormatFlagIsNonInterleaved != 0;
        let channels = asbd.mChannelsPerFrame as usize;
        let frames = unsafe { sb.num_samples() } as usize;
        let bb = unsafe { sb.data_buffer() }.context("audio: no data buffer")?;
        let len = unsafe { bb.data_length() };
        if len < frames * channels * 4 {
            bail!("audio: {len} bytes for {frames}x{channels} floats");
        }
        let mut raw = vec![0u8; len];
        let st = unsafe { bb.copy_data_bytes(0, len, std::ptr::NonNull::new(raw.as_mut_ptr() as *mut _).unwrap()) };
        if st != 0 {
            bail!("audio: CMBlockBufferCopyDataBytes {st}");
        }
        let floats: Vec<f32> = raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        sound.push_capture(&floats, frames, channels, planar);
        Ok(())
    }

    /// One of ScreenCaptureKit's samples; those without an image buffer (status-only) are skipped.
    fn frame(&self, sb: &CMSampleBuffer) -> anyhow::Result<()> {
        let Some(pb) = (unsafe { sb.image_buffer() }) else {
            return Ok(()); // status-only sample (started/stopped/idle)
        };
        self.picture(&pb)
    }

    /// One frame: to VideoToolbox when the client runs a keelOS::Video stream (the
    /// CVPixelBuffer as it is, zero copy), else a full-screen BitmapUpdate, tightly
    /// packed. A full channel drops the frame (the client is behind, a newer one follows).
    fn picture(&self, pb: &objc2_core_video::CVPixelBuffer) -> anyhow::Result<()> {
        self.ivars().pictures.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(v) = &self.ivars().video {
            let (w, h) = unsafe { (CVPixelBufferGetWidth(&pb) as u32, CVPixelBufferGetHeight(&pb) as u32) };
            // (this Mac's own desktop is never a screen of few colours: always H.264)
            match v.begin(w, h, false) {
                crate::video::Go::Encode { stream, key, .. } => {
                    let mut enc = self.ivars().encoder.lock().unwrap();
                    if enc.as_ref().map(|(_, s)| *s) != Some(stream) {
                        *enc = None; // the old stream's encoder, and its drain thread, go
                        // 6 Mbps: 1080p30 over a home uplink (10 burst to 14 and queued, 200 ms
                        // spikes); 12 at 60 a second on the local network (video.rs kbps())
                        // (the stream's size: the desktop's, or smaller after the client's SIZE;
                        // VideoToolbox scales the frames it is given to the session's size)
                        let (ow, oh) = v.stream_size();
                        match crate::encoder::Encoder::new(ow, oh, v.fps() as u32, v.kbps(), v.range()) {
                            Ok((e, rx)) => {
                                let v = v.clone();
                                // encoded frames come out on VideoToolbox's thread into rx;
                                // this thread turns them into FRAME messages, in order
                                std::thread::Builder::new().name("h264-out".into()).spawn(move || {
                                    while let Ok(f) = rx.recv() {
                                        v.frame_out(stream, f.key, &f.data, f.pts_us);
                                    }
                                })?;
                                *enc = Some((e, stream));
                            }
                            Err(e) => {
                                warn!("H.264 encoder: {e:#} — this connection stays on bitmaps");
                                v.abort(stream);
                                v.disable();
                                return Ok(());
                            }
                        }
                    }
                    if let Some((e, _)) = enc.as_ref() {
                        if let Err(err) = e.encode(&pb, crate::video::now_us(), key) {
                            warn!("H.264 encode: {err:#}");
                            v.abort(stream);
                        }
                    }
                    return Ok(());
                }
                crate::video::Go::Busy => return Ok(()), // the client has enough in flight
                crate::video::Go::NoVideo => {
                    // bitmaps: drop a leftover encoder from a stream that ended
                    if let Ok(mut enc) = self.ivars().encoder.try_lock() {
                        *enc = None;
                    }
                    // the capture may run at the local network's 60: bitmaps stay at fps()
                    let mut last = self.ivars().bitmap_at.lock().unwrap();
                    if last.is_some_and(|t| t.elapsed() < Duration::from_micros(900_000 / fps() as u64)) {
                        return Ok(());
                    }
                    *last = Some(std::time::Instant::now());
                }
            }
        }
        unsafe {
            if CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags::ReadOnly) != 0 {
                bail!("CVPixelBufferLockBaseAddress");
            }
        }
        let r = (|| {
            let (w, h) = unsafe { (CVPixelBufferGetWidth(&pb), CVPixelBufferGetHeight(&pb)) };
            let stride = unsafe { CVPixelBufferGetBytesPerRow(&pb) };
            let base = unsafe { CVPixelBufferGetBaseAddress(&pb) } as *const u8;
            if base.is_null() || w == 0 || h == 0 {
                bail!("empty pixel buffer");
            }
            let (w16, h16) = (
                NonZeroU16::new(u16::try_from(w)?).context("width")?,
                NonZeroU16::new(u16::try_from(h)?).context("height")?,
            );
            let mut data = BytesMut::with_capacity(w * h * 4);
            for y in 0..h {
                let row = unsafe { std::slice::from_raw_parts(base.add(y * stride), w * 4) };
                data.extend_from_slice(row);
            }
            Ok(DisplayUpdate::Bitmap(BitmapUpdate {
                x: 0,
                y: 0,
                width: w16,
                height: h16,
                // X, not A: what the compositor leaves in the alpha byte is nobody's
                // business (keel-rdp sends BgrX32 too)
                format: PixelFormat::BgrX32,
                data: data.freeze(),
                stride: NonZeroUsize::new(w * 4).context("stride")?,
            }))
        })();
        unsafe {
            CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags::ReadOnly);
        }
        match self.ivars().tx.try_send(r?) {
            Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                self.ivars().dead.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod within_tests {
    use super::*;

    /// In time: the result, nothing counted, `late` not called.
    #[test]
    fn in_time() {
        static STUCK: AtomicUsize = AtomicUsize::new(0);
        let r = within(Duration::from_secs(2), &STUCK, |_| Ok(7), |_| panic!("late")).unwrap();
        assert_eq!(r, Some(7));
        assert_eq!(STUCK.load(Ordering::Relaxed), 0);
        let e = within(Duration::from_secs(2), &STUCK, |_| -> anyhow::Result<u8> { bail!("no") }, |_| panic!("late"));
        assert!(e.is_err());
    }

    /// Too late: None at once after the wait, counted while the work is still out and told
    /// through its flag; its result goes to `late`, and the count is back at 0.
    #[test]
    fn too_late() {
        static STUCK: AtomicUsize = AtomicUsize::new(0);
        let (ltx, lrx) = std::sync::mpsc::channel();
        let t = Instant::now();
        let r = within(
            Duration::from_millis(100),
            &STUCK,
            |off| {
                std::thread::sleep(Duration::from_millis(600));
                Ok(off.load(Ordering::Relaxed))
            },
            move |r| ltx.send(r.unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(r, None);
        assert!(t.elapsed() < Duration::from_millis(400));
        assert_eq!(STUCK.load(Ordering::Relaxed), 1);
        // (the work saw that it was left behind)
        assert!(lrx.recv_timeout(Duration::from_secs(3)).unwrap());
        for _ in 0..100 {
            if STUCK.load(Ordering::Relaxed) == 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("still counted as stuck");
    }
}

/// On the real system (Screen Recording allowed for whoever runs the test): --ignored.
#[cfg(test)]
mod cg_tests {
    use super::*;

    fn main_screen() -> Screen {
        let id = objc2_core_graphics::CGMainDisplayID();
        crate::vdisplay::screen_now(id).expect("the main display")
    }

    /// The other way in gives the session a full-screen bitmap of the display's size.
    #[test]
    #[ignore]
    fn cg_gives_a_bitmap() {
        let screen = main_screen();
        let (tx, mut rx) = tokio::sync::mpsc::channel(DEPTH);
        let output = Output::new(tx, None, None, Arc::new(AtomicBool::new(false)));
        let stream = cg_start(screen, &output, 30).unwrap();
        let t = Instant::now();
        let got = loop {
            match rx.try_recv() {
                Ok(DisplayUpdate::Bitmap(b)) => break b,
                _ if t.elapsed() > Duration::from_secs(5) => panic!("no bitmap in 5 s"),
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        assert_eq!((u32::from(got.width.get()), u32::from(got.height.get())), (screen.width, screen.height));
        assert_eq!(got.data.len(), (screen.width * screen.height * 4) as usize);
        // (a picture, not one colour: some byte differs from the first pixel's)
        assert!(got.data.chunks_exact(4).any(|p| p[..3] != got.data[..3]), "one flat colour");
        assert!(output.ivars().pictures.load(Ordering::Relaxed));
        drop(stream);
    }

    /// VideoToolbox takes the stream's IOSurface-backed buffers: an H.264 key frame comes out.
    #[test]
    #[ignore]
    fn cg_frames_encode() {
        let screen = main_screen();
        let (enc, out) = crate::encoder::Encoder::new(screen.width, screen.height, 30, 6000, crate::encoder::Range::Limited).unwrap();
        let first = AtomicBool::new(true);
        let stream = cg_stream(screen, 30, move |pb| {
            if let Some(pb) = pb {
                enc.encode(pb, crate::video::now_us(), first.swap(false, Ordering::Relaxed)).unwrap();
            }
        })
        .unwrap();
        let f = out.recv_timeout(Duration::from_secs(5)).expect("an encoded frame in 5 s");
        assert!(f.key);
        assert!(f.data.len() > 100, "{} bytes", f.data.len());
        drop(stream);
    }
}

#[cfg(test)]
mod step_tests {
    use super::*;

    /// A step gives back what its call gave and is no longer "in progress" afterwards; the
    /// watchdog's thread ends with the capture's.
    #[test]
    fn steps_are_recorded() {
        let steps = Steps::new();
        let end = StepsEnd(steps.clone());
        assert_eq!(steps.step("a", || 7), 7);
        steps.step("b", || std::thread::sleep(Duration::from_millis(20)));
        {
            let st = steps.0.lock().unwrap();
            assert!(st.now.is_none());
            assert_eq!(st.took.iter().map(|(n, _)| *n).collect::<Vec<_>>(), ["a", "b"]);
            assert!(st.took[1].1 >= 20);
        }
        drop(end);
        assert!(steps.0.lock().unwrap().over);
    }

    /// The real thing, by hand (takes 12 s, writes a file into the state folder's logs):
    /// `cargo test --release -- --ignored stalled_step_is_said_and_sampled --nocapture`.
    /// A step that does not come back is said after STEP_SLOW and this process's stacks are
    /// written, with this test's own frame in them.
    #[test]
    #[ignore]
    fn stalled_step_is_said_and_sampled() {
        let dir = crate::state_root().join("logs");
        let before: std::collections::HashSet<_> =
            std::fs::read_dir(&dir).map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).collect()).unwrap_or_default();
        let steps = Steps::new();
        let _end = StepsEnd(steps.clone());
        steps.step("a call that hangs (test)", || std::thread::sleep(STEP_SLOW + Duration::from_secs(7)));
        let new: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| !before.contains(p) && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("capture-stall-")))
            .collect();
        assert_eq!(new.len(), 1, "{new:?}");
        let text = std::fs::read_to_string(&new[0]).unwrap();
        assert!(text.contains("stalled_step_is_said_and_sampled"), "the sample does not show this test's thread");
        let _ = std::fs::remove_file(&new[0]);
    }
}
