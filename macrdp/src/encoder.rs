//! VideoToolbox H.264 for the keelOS::Video channel (docs/design.md "编码"): the M-series
//! media engine encodes the ScreenCaptureKit frames (their CVPixelBuffer, zero copy) in
//! real-time mode without frame reordering; the output is turned from AVCC (length-prefixed
//! NAL units) into Annex B (start codes) with SPS/PPS before every keyframe, which is what
//! codec_id 3 means on the wire (keelOS docs/71 §4.4) and what kRDPclient's Media Foundation
//! decoder takes.

use std::ffi::c_void;
use std::ptr::NonNull;

use anyhow::{Context, anyhow, bail};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMBlockBuffer, CMSampleBuffer, CMTime, CMTimeFlags, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    kCMSampleAttachmentKey_NotSync, kCMVideoCodecType_H264,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferPool, kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_sRGB,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelBufferWidthKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty, kVTCompressionPropertyKey_AllowFrameReordering,
    kVTCompressionPropertyKey_AverageBitRate, kVTCompressionPropertyKey_DataRateLimits,
    kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxFrameDelayCount, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_H264_Main_AutoLevel,
    VTPixelTransferSession, kVTPixelTransferPropertyKey_DestinationColorPrimaries, kVTPixelTransferPropertyKey_DestinationTransferFunction,
    kVTPixelTransferPropertyKey_DestinationYCbCrMatrix, kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
};
use tracing::{debug, warn};

/// One encoded picture, Annex B, ready for a FRAME message.
pub struct Encoded {
    pub data: Vec<u8>,
    pub key: bool,
    /// the capture_us the caller passed to encode()
    pub pts_us: u64,
}

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    /// the callback's refcon: a leaked Box<Sender>, freed in Drop after the session is gone
    refcon: *mut std::sync::mpsc::Sender<Encoded>,
    pub width: u32,
    pub height: u32,
    /// Some: the pictures are made YUV here, not by the encoder (`own_yuv`)
    yuv: Option<Yuv>,
}

/// The range of an H.264 stream's samples.
///
/// Limited: 16..235 is black to white (video's range; what every client reads when it knows no
/// better, and what keel's own agents write). Full: 0..255, the range a screen's picture is in
/// already, with 36 more levels and nothing squeezed and stretched back. A stream says which
/// it is (the SPS's video_full_range_flag); a client that goes by that says so in CAPS
/// (video.rs `H264_READS_RANGE`) and gets Full (user 2026-12-21: "两边一起改成全范围").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    Limited,
    Full,
}

/// Does this program turn the screen's BGRA into YUV itself, before the encoder?
///
/// For the full range: always, the encoder writes the range of the pictures it is given.
///
/// For the limited range a real Mac's encoder does it right when it is given BGRA. In a macOS
/// virtual machine the picture arrived as if its range had been stretched once more: a sidebar
/// of 242 was 255, a blue of 246 was 255, light greys were gone (user 2026-12-21, measured in a
/// screenshot; the same guest in the host's console looked right). So in a virtual machine the
/// conversion is done here too, and the encoder gets YUV it has nothing to decide about.
/// MACRDP_VIDEO_YUV=1 / 0: on or off wherever this runs (0 with the full range gives the
/// limited one: the client goes by the stream).
fn own_yuv(range: Range) -> bool {
    match std::env::var("MACRDP_VIDEO_YUV").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => range == Range::Full || crate::guest::is_guest(),
    }
}

/// BGRA to 4:2:0 YUV of one range, BT.709 (VideoToolbox's pixel transfer, on the GPU).
struct Yuv {
    session: CFRetained<VTPixelTransferSession>,
    pool: CFRetained<CVPixelBufferPool>,
}

impl Yuv {
    fn new(width: u32, height: u32, range: Range) -> anyhow::Result<Yuv> {
        let mut raw: *mut VTPixelTransferSession = std::ptr::null_mut();
        let st = unsafe { VTPixelTransferSession::create(None, NonNull::from(&mut raw)) };
        if st != 0 || raw.is_null() {
            bail!("VTPixelTransferSessionCreate: {st}");
        }
        let session = unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw)) };
        // (the transfer function stays sRGB's: the tones are the screen's, only the matrix and
        // the range are video's)
        for (key, value) in unsafe {
            [
                (kVTPixelTransferPropertyKey_DestinationColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2),
                (kVTPixelTransferPropertyKey_DestinationTransferFunction, kCVImageBufferTransferFunction_sRGB),
                (kVTPixelTransferPropertyKey_DestinationYCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2),
            ]
        } {
            let v: &CFType = value;
            let st = unsafe { VTSessionSetProperty(&session, key, Some(v)) };
            if st != 0 {
                bail!("VTPixelTransferSession property {key}: {st}");
            }
        }
        let format = CFNumber::new_i32(match range {
            Range::Limited => kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            Range::Full => kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
        } as i32);
        let (w, h) = (CFNumber::new_i32(width as i32), CFNumber::new_i32(height as i32));
        let surface = CFDictionary::<CFType, CFType>::from_slices(&[], &[]);
        let keys: [&CFType; 4] = unsafe { [kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey, kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey] };
        let values: [&CFType; 4] = [&format, &w, &h, &surface];
        let attrs = CFDictionary::from_slices(&keys, &values);
        let attrs: &CFDictionary = unsafe { std::mem::transmute::<&CFDictionary<CFType, CFType>, &CFDictionary>(&attrs) };
        let mut raw: *mut CVPixelBufferPool = std::ptr::null_mut();
        let st = unsafe { CVPixelBufferPool::create(None, None, Some(attrs), NonNull::from(&mut raw)) };
        if st != 0 || raw.is_null() {
            bail!("CVPixelBufferPoolCreate: {st}");
        }
        Ok(Yuv { session, pool: unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw)) } })
    }

    fn convert(&self, image: &CVImageBuffer) -> anyhow::Result<CFRetained<CVPixelBuffer>> {
        let mut raw: *mut CVPixelBuffer = std::ptr::null_mut();
        let st = unsafe { CVPixelBufferPool::create_pixel_buffer(None, &self.pool, NonNull::from(&mut raw)) };
        if st != 0 || raw.is_null() {
            bail!("CVPixelBufferPoolCreatePixelBuffer: {st}");
        }
        let out = unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw)) };
        let st = unsafe { self.session.transfer_image(image, &out) };
        if st != 0 {
            bail!("VTPixelTransferSessionTransferImage: {st}");
        }
        Ok(out)
    }
}

impl Drop for Yuv {
    fn drop(&mut self) {
        unsafe { self.session.invalidate() };
    }
}

// The session and the sender are used from the encoding thread only; VideoToolbox calls the
// output callback on its own thread, which touches only the Sender (Send + Sync).
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32, range: Range) -> anyhow::Result<(Encoder, std::sync::mpsc::Receiver<Encoded>)> {
        let (tx, rx) = std::sync::mpsc::channel::<Encoded>();
        let refcon = Box::into_raw(Box::new(tx));
        let mut raw: *mut VTCompressionSession = std::ptr::null_mut();
        // Apple Silicon's low-latency rate-control encoder (macOS 11+): made for real-time
        // streaming — no frame reordering, minimal encoder delay. Typing felt slow with the
        // default encoder (user 2026-11-09); every ms in the loop counts.
        let spec = {
            let k: &CFType = unsafe { kVTVideoEncoderSpecification_EnableLowLatencyRateControl };
            CFDictionary::from_slices(&[k], &[kCFBooleanTrue()])
        };
        let spec: &CFDictionary = unsafe { std::mem::transmute::<&CFDictionary<CFType, CFType>, &CFDictionary>(&spec) };
        let st = unsafe {
            VTCompressionSession::create(
                None,
                width as i32,
                height as i32,
                kCMVideoCodecType_H264,
                Some(spec),
                None,
                None,
                Some(output),
                refcon as *mut c_void,
                NonNull::from(&mut raw),
            )
        };
        if st != 0 || raw.is_null() {
            unsafe { drop(Box::from_raw(refcon)) };
            bail!("VTCompressionSessionCreate: {st}");
        }
        let session = unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw)) };
        let yuv = if own_yuv(range) {
            match Yuv::new(width, height, range) {
                Ok(y) => {
                    tracing::info!(?range, "VideoToolbox: pictures go to the encoder as BT.709 YUV made here");
                    Some(y)
                }
                Err(e) => {
                    warn!("VideoToolbox: no YUV conversion of our own, the encoder converts: {e:#}");
                    None
                }
            }
        } else {
            None
        };
        let e = Encoder { session, refcon, width, height, yuv };
        // Properties are tuning, not requirements: the hardware encoder refuses some of them
        // (MaxFrameDelayCount is -12900 kVTPropertyNotSupportedErr on the M4) and that must not
        // cost us the stream. Each failure is logged once, at session creation.
        e.set("RealTime", unsafe { kVTCompressionPropertyKey_RealTime }, kCFBooleanTrue());
        e.set("AllowFrameReordering", unsafe { kVTCompressionPropertyKey_AllowFrameReordering }, kCFBooleanFalse());
        e.set("ProfileLevel", unsafe { kVTCompressionPropertyKey_ProfileLevel }, unsafe {
            kVTProfileLevel_H264_Main_AutoLevel
        });
        // Keyframes are ours to decide (START, KEYFRAME_REQUEST); a long interval keeps VT from
        // inserting its own. 0 would mean "only the first".
        e.set_num("MaxKeyFrameInterval", unsafe { kVTCompressionPropertyKey_MaxKeyFrameInterval }, 3600.0);
        e.set_num("ExpectedFrameRate", unsafe { kVTCompressionPropertyKey_ExpectedFrameRate }, fps as f64);
        e.set_num("AverageBitRate", unsafe { kVTCompressionPropertyKey_AverageBitRate }, (bitrate_kbps as f64) * 1000.0);
        // AverageBitRate is a soft target: a busy picture made VT burst to 1.4x it, which over a
        // home uplink queued in TCP and showed as 200 ms latency spikes (user, from the office,
        // 2026-11-09). DataRateLimits is the hard cap: at most this many bytes per second
        // (average + 10 % headroom), so bursts are bounded by the window, not the content.
        {
            let bytes_per_s = CFNumber::new_cgfloat((bitrate_kbps as f64) * 1000.0 / 8.0 * 1.1);
            let one_second = CFNumber::new_cgfloat(1.0);
            let limits = objc2_core_foundation::CFArray::from_objects(&[&*bytes_per_s, &*one_second]);
            let limits: &CFType = &limits;
            e.set("DataRateLimits", unsafe { kVTCompressionPropertyKey_DataRateLimits }, limits);
        }
        // one frame in, one frame out: no pipelining latency (not every encoder has it)
        e.set_num("MaxFrameDelayCount", unsafe { kVTCompressionPropertyKey_MaxFrameDelayCount }, 0.0);
        // Profile (user 2026-11-09: "速度优先可以作为缺省的 profile"): MACRDP_VIDEO_PROFILE=
        // speed (default) — the ms saved per frame matter more than the bits on a desktop of
        // text; quality — let the encoder spend its time, for pictures/video over a fat link.
        let speed = std::env::var("MACRDP_VIDEO_PROFILE").map_or(true, |p| p != "quality");
        e.set(
            "PrioritizeEncodingSpeedOverQuality",
            unsafe { kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality },
            if speed { kCFBooleanTrue() } else { kCFBooleanFalse() },
        );
        debug!(profile = if speed { "speed" } else { "quality" }, "VideoToolbox profile");
        let st = unsafe { e.session.prepare_to_encode_frames() };
        if st != 0 {
            warn!("VTCompressionSessionPrepareToEncodeFrames: {st} (going on)");
        }
        debug!(width, height, fps, bitrate_kbps, "VideoToolbox H.264 session");
        Ok((e, rx))
    }

    fn set(&self, name: &str, key: &CFString, value: &CFType) {
        let st = unsafe { VTSessionSetProperty(&self.session, key, Some(value)) };
        if st != 0 {
            // -12900 kVTPropertyNotSupportedErr for MaxFrameDelayCount on the M4 is expected
            tracing::info!(name, status = st, "VideoToolbox: property not taken (going on without it)");
        }
    }

    fn set_num(&self, name: &str, key: &CFString, v: f64) {
        let n = CFNumber::new_cgfloat(v);
        self.set(name, key, &n)
    }

    /// Encode one picture. `pts_us` becomes the presentation time and comes back in `Encoded`.
    /// The output arrives on the receiver from VideoToolbox's thread, usually within a few ms.
    pub fn encode(&self, image: &CVImageBuffer, pts_us: u64, force_key: bool) -> anyhow::Result<()> {
        let pts = CMTime { value: pts_us as i64, timescale: 1_000_000, flags: CMTimeFlags::Valid, epoch: 0 };
        let dur = CMTime { value: 0, timescale: 1_000_000, flags: CMTimeFlags::empty(), epoch: 0 };
        let props = force_key.then(|| {
            // an untyped CFDictionary<CFType, CFType>, which is what encode_frame takes
            let k: &CFType = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
            CFDictionary::from_slices(&[k], &[kCFBooleanTrue()])
        });
        let mut flags = VTEncodeInfoFlags::empty();
        // CFDictionary<K, V>'s parameters are PhantomData only (same layout); encode_frame
        // wants the untyped CFDictionary<Opaque, Opaque>
        let props: Option<&CFDictionary> =
            props.as_deref().map(|d| unsafe { std::mem::transmute::<&CFDictionary<CFType, CFType>, &CFDictionary>(d) });
        let converted = match &self.yuv {
            Some(y) => Some(y.convert(image)?),
            None => None,
        };
        let image = converted.as_deref().unwrap_or(image);
        // the pts doubles as the per-frame refcon so the callback can report it
        let st = unsafe { self.session.encode_frame(image, pts, dur, props, pts_us as usize as *mut c_void, &mut flags) };
        if st != 0 {
            bail!("VTCompressionSessionEncodeFrame: {st}");
        }
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            // flush and stop: no callback runs after Invalidate returns
            let _ = self.session.complete_frames(CMTime { value: 0, timescale: 1, flags: CMTimeFlags::empty(), epoch: 0 });
            self.session.invalidate();
            drop(Box::from_raw(self.refcon));
        }
    }
}

fn kCFBooleanTrue() -> &'static CFType {
    unsafe { objc2_core_foundation::kCFBooleanTrue }.expect("kCFBooleanTrue")
}

fn kCFBooleanFalse() -> &'static CFType {
    unsafe { objc2_core_foundation::kCFBooleanFalse }.expect("kCFBooleanFalse")
}

/// Frames the encoder took and gave nothing for (all sessions; vms.rs's timing line says it).
pub static DROPPED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// VideoToolbox's output callback: one compressed frame -> Annex B -> the channel.
unsafe extern "C-unwind" fn output(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    let tx = unsafe { &*(refcon as *const std::sync::mpsc::Sender<Encoded>) };
    if status != 0 {
        warn!(status, "VideoToolbox: frame failed");
        return;
    }
    let Some(sb) = (unsafe { sample.as_ref() }) else {
        // the rate control left this frame out
        DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return;
    };
    match unsafe { annex_b(sb) } {
        Ok((data, key)) => {
            let _ = tx.send(Encoded { data, key, pts_us: frame_refcon as usize as u64 });
        }
        Err(e) => warn!("VideoToolbox: {e:#}"),
    }
}

/// The sample's NAL units with start codes; SPS and PPS first when it is a keyframe.
unsafe fn annex_b(sb: &CMSampleBuffer) -> anyhow::Result<(Vec<u8>, bool)> {
    // keyframe unless the first sample's attachments say NotSync
    let key = unsafe { sb.sample_attachments_array(false) }
        .and_then(|arr| {
            if unsafe { arr.count() } == 0 {
                return None;
            }
            let d = unsafe { arr.value_at_index(0) } as *const CFDictionary;
            let d = unsafe { d.as_ref() }?;
            let v = unsafe { d.value(kCMSampleAttachmentKey_NotSync as *const CFString as *const c_void) };
            if v.is_null() {
                return Some(true);
            }
            let b = unsafe { &*(v as *const CFBoolean) };
            Some(!b.value())
        })
        .unwrap_or(true);

    let mut out = Vec::with_capacity(64 * 1024);
    let mut nal_len_size = 4usize;
    if key {
        let fmt = unsafe { sb.format_description() }.context("no format description")?;
        // what the stream says of its range (the client reads it as limited, `own_yuv`): in
        // the log at each keyframe, which are few
        let full = unsafe { fmt.extension(objc2_core_media::kCMFormatDescriptionExtension_FullRangeVideo) }
            .and_then(|v| v.downcast::<CFBoolean>().ok())
            .map(|b| b.value());
        tracing::info!(full_range = ?full, "H.264 keyframe");
        let mut count = 0usize;
        let mut hdr = 0i32;
        let st = unsafe {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                &fmt,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut count,
                &mut hdr,
            )
        };
        if st != 0 {
            bail!("H264ParameterSetAtIndex(count): {st}");
        }
        nal_len_size = hdr.max(1) as usize;
        for i in 0..count {
            let (mut p, mut n) = (std::ptr::null::<u8>(), 0usize);
            let st = unsafe {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(&fmt, i, &mut p, &mut n, std::ptr::null_mut(), std::ptr::null_mut())
            };
            if st != 0 || p.is_null() {
                bail!("H264ParameterSetAtIndex({i}): {st}");
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(unsafe { std::slice::from_raw_parts(p, n) });
        }
    }

    let bb: CFRetained<CMBlockBuffer> = unsafe { sb.data_buffer() }.context("no data buffer")?;
    let len = unsafe { bb.data_length() };
    let mut avcc = vec![0u8; len];
    let st = unsafe { bb.copy_data_bytes(0, len, NonNull::new(avcc.as_mut_ptr() as *mut c_void).unwrap()) };
    if st != 0 {
        bail!("CMBlockBufferCopyDataBytes: {st}");
    }
    // length-prefixed NAL units -> start codes
    let mut i = 0usize;
    while i + nal_len_size <= avcc.len() {
        let mut n = 0usize;
        for b in &avcc[i..i + nal_len_size] {
            n = (n << 8) | *b as usize;
        }
        i += nal_len_size;
        let end = (i + n).min(avcc.len());
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[i..end]);
        i = end;
    }
    if out.is_empty() {
        return Err(anyhow!("empty access unit"));
    }
    Ok((out, key))
}

#[cfg(test)]
mod yuv_tests {
    use super::*;
    use objc2_core_video::{
        CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetDataSize,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
    };

    /// A BGRA picture of one grey, as the capture gives them (an IOSurface behind it).
    fn grey(w: usize, h: usize, v: u8) -> CFRetained<CVPixelBuffer> {
        let surface = CFDictionary::<CFType, CFType>::from_slices(&[], &[]);
        let keys: [&CFType; 1] = unsafe { [kCVPixelBufferIOSurfacePropertiesKey] };
        let values: [&CFType; 1] = [&surface];
        let attrs = CFDictionary::from_slices(&keys, &values);
        let attrs: &CFDictionary = unsafe { std::mem::transmute::<&CFDictionary<CFType, CFType>, &CFDictionary>(&attrs) };
        let mut raw: *mut CVPixelBuffer = std::ptr::null_mut();
        unsafe {
            assert_eq!(CVPixelBufferCreate(None, w, h, kCVPixelFormatType_32BGRA, Some(attrs), NonNull::from(&mut raw)), 0);
            let b = CFRetained::from_raw(NonNull::new(raw).unwrap());
            CVPixelBufferLockBaseAddress(&b, CVPixelBufferLockFlags::empty());
            std::ptr::write_bytes(CVPixelBufferGetBaseAddress(&b) as *mut u8, v, CVPixelBufferGetDataSize(&b));
            CVPixelBufferUnlockBaseAddress(&b, CVPixelBufferLockFlags::empty());
            b
        }
    }

    /// The conversion gives what the client reads: 16..235 for 0..255 or the values themselves,
    /// grey without colour.
    #[test]
    fn greys_come_out_in_the_range_asked_for() {
        for (range, v, want) in [
            (Range::Limited, 0u8, 16i32),
            (Range::Limited, 128, 126),
            (Range::Limited, 242, 224),
            (Range::Limited, 255, 235),
            (Range::Full, 0, 0),
            (Range::Full, 128, 128),
            (Range::Full, 242, 242),
            (Range::Full, 255, 255),
        ] {
            let y = Yuv::new(640, 360, range).unwrap();
            let out = y.convert(&grey(640, 360, v)).unwrap();
            unsafe {
                CVPixelBufferLockBaseAddress(&out, CVPixelBufferLockFlags::ReadOnly);
                let luma = *(CVPixelBufferGetBaseAddressOfPlane(&out, 0) as *const u8).add(100 * CVPixelBufferGetBytesPerRowOfPlane(&out, 0) + 100) as i32;
                let chroma = *(CVPixelBufferGetBaseAddressOfPlane(&out, 1) as *const u8).add(50 * CVPixelBufferGetBytesPerRowOfPlane(&out, 1) + 100) as i32;
                CVPixelBufferUnlockBaseAddress(&out, CVPixelBufferLockFlags::ReadOnly);
                assert!((luma - want).abs() <= 1, "grey {v}: Y {luma}, not {want}");
                assert!((chroma - 128).abs() <= 1, "grey {v}: chroma {chroma}");
            }
        }
    }

    /// The encoder takes the converted pictures and gives a keyframe.
    #[test]
    fn the_encoder_takes_converted_pictures() {
        let (mut e, rx) = Encoder::new(640, 360, 30, 2000, Range::Limited).unwrap();
        e.yuv = Some(Yuv::new(640, 360, Range::Limited).unwrap());
        e.encode(&grey(640, 360, 200), 0, true).unwrap();
        let out = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("a frame");
        assert!(out.key && out.data.len() > 20);
        assert_eq!(sps_full_range(&out.data), Some(false));
    }

    /// Asked for the full range, the stream says so: the client goes by this flag.
    #[test]
    fn a_full_range_stream_says_so() {
        let (e, rx) = Encoder::new(640, 360, 30, 2000, Range::Full).unwrap();
        assert!(e.yuv.is_some());
        e.encode(&grey(640, 360, 200), 0, true).unwrap();
        let out = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("a frame");
        assert_eq!(sps_full_range(&out.data), Some(true));
    }

    /// video_full_range_flag of the first SPS in an Annex B stream (None: it does not say).
    /// Reads only what Apple's encoders write: Main or High, no scaling lists.
    fn sps_full_range(annex_b: &[u8]) -> Option<bool> {
        let start = annex_b.windows(5).position(|w| w[..4] == [0, 0, 0, 1] && w[4] & 0x1f == 7)? + 5;
        let end = annex_b[start..].windows(3).position(|w| w == [0, 0, 1]).map_or(annex_b.len(), |n| start + n);
        // (emulation prevention bytes out)
        let mut rbsp = Vec::new();
        for (i, b) in annex_b[start..end].iter().enumerate() {
            if !(*b == 3 && i >= 2 && annex_b[start + i - 1] == 0 && annex_b[start + i - 2] == 0) {
                rbsp.push(*b);
            }
        }
        let mut at = 0usize;
        let mut bit = |n: u32| -> Option<u32> {
            let mut v = 0;
            for _ in 0..n {
                v = v << 1 | (*rbsp.get(at / 8)? >> (7 - at % 8) & 1) as u32;
                at += 1;
            }
            Some(v)
        };
        let profile = bit(8)?;
        bit(16)?;
        let mut ue = |bit: &mut dyn FnMut(u32) -> Option<u32>| -> Option<u32> {
            let mut zeros = 0;
            while bit(1)? == 0 {
                zeros += 1;
            }
            Some((1 << zeros) - 1 + bit(zeros)?)
        };
        ue(&mut bit)?; // seq_parameter_set_id
        if [100, 110, 122, 244, 44, 83, 86, 118, 128].contains(&profile) {
            let chroma = ue(&mut bit)?;
            if chroma == 3 {
                bit(1)?;
            }
            ue(&mut bit)?;
            ue(&mut bit)?;
            bit(1)?;
            if bit(1)? == 1 {
                return None; // scaling lists
            }
        }
        ue(&mut bit)?; // log2_max_frame_num
        match ue(&mut bit)? {
            0 => {
                ue(&mut bit)?;
            }
            1 => return None,
            _ => {}
        }
        ue(&mut bit)?; // max_num_ref_frames
        bit(1)?;
        ue(&mut bit)?;
        ue(&mut bit)?;
        if bit(1)? == 0 {
            bit(1)?;
        }
        bit(1)?;
        if bit(1)? == 1 {
            for _ in 0..4 {
                ue(&mut bit)?;
            }
        }
        if bit(1)? == 0 {
            return None; // no VUI
        }
        if bit(1)? == 1 && bit(8)? == 255 {
            bit(32)?;
        }
        if bit(1)? == 1 {
            bit(1)?;
        }
        if bit(1)? == 0 {
            return None; // no video_signal_type
        }
        bit(3)?;
        Some(bit(1)? == 1)
    }
}
