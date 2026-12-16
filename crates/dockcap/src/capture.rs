//! ScreenCaptureKit capture of one display into a [`FrameSink`] (macOS only).
//!
//! Ownership rules:
//! * Every locked pixel buffer is unlocked by a guard, so a sink cannot leave one locked.
//! * A [`CaptureSession`] that cannot be stopped is handed back inside [`StopFailure`] instead
//!   of being dropped, so the caller keeps ownership of a stream that may still be running.
//! * The sink's `end` is called exactly once per session, including when the stream stops by
//!   itself or the session is dropped.

mod timing;
pub use timing::{Intervals, TimingSnapshot};

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_foundation::{kCFRunLoopDefaultMode, CFArray, CFRunLoop, CFRunLoopRunResult};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{kCVReturnSuccess, CVPixelBuffer, CVPixelBufferLockFlags};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString, NSValue,
};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamFrameInfoContentScale, SCStreamFrameInfoDirtyRects,
    SCStreamFrameInfoScaleFactor, SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
    SCWindow,
};

use crate::display::{display_info, DisplayId};
use crate::error::CaptureError;
use crate::geometry::{DirtyRegion, Rect};
use crate::sink::{FrameMeta, FrameSink, PixelFormat};
use crate::supervisor::{Backend, Session, Target};
pub use crate::topology::DisplayFilter;

/// A capture throttle, independent of the monitor's programmed timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameRate {
    /// Let ScreenCaptureKit follow the display's native refresh rate.
    DisplayRefresh,
    /// Limit update delivery to a positive number of frames per second.
    Capped(u32),
}
impl FrameRate {
    fn minimum_interval(self) -> Result<CMTime, CaptureError> {
        match self {
            // SAFETY: finite zero with a positive timescale is a valid CMTime.
            Self::DisplayRefresh => Ok(unsafe { CMTime::new(0, 1) }),
            Self::Capped(fps) if fps > 0 && fps <= i32::MAX as u32 => {
                // SAFETY: the guarded rate fits a positive CMTimeScale.
                Ok(unsafe { CMTime::new(1, fps as i32) })
            }
            Self::Capped(_) => Err(CaptureError::InvalidConfiguration(
                "capture frame-rate cap must be in 1..=i32::MAX".into(),
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CaptureConfig {
    /// Output size in pixels. `None` uses the display's current mode size.
    pub size: Option<(usize, usize)>,
    pub frame_rate: FrameRate,
    /// Frames ScreenCaptureKit may queue for us; higher uses more memory.
    pub queue_depth: isize,
    pub show_cursor: bool,
    pub max_dirty_rects: usize,
    pub start_timeout: Duration,
    pub stop_timeout: Duration,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            size: None,
            frame_rate: FrameRate::Capped(60),
            queue_depth: 3,
            show_cursor: true,
            max_dirty_rects: 16,
            start_timeout: Duration::from_secs(10),
            stop_timeout: Duration::from_secs(5),
        }
    }
}

/// Reported by a stream to the supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// macOS (or an error) ended the stream without a stop request from us.
    StoppedByError { display: DisplayId, message: String },
}

/// Counters the receiver keeps; read through [`CaptureSession::counters`].
#[derive(Debug, Default)]
struct Counters {
    frames_delivered: AtomicU64,
    frames_skipped_status: AtomicU64,
    frames_unreadable: AtomicU64,
    sink_errors: AtomicU64,
    callback_panics: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CounterSnapshot {
    pub frames_delivered: u64,
    pub frames_skipped_status: u64,
    pub frames_unreadable: u64,
    pub sink_errors: u64,
    pub callback_panics: u64,
}

struct ReceiverState {
    display: DisplayId,
    sink: Mutex<Box<dyn FrameSink>>,
    events: Mutex<Sender<StreamEvent>>,
    counters: Counters,
    timing: Mutex<timing::Tracker>,
    sequence: AtomicU64,
    last_scale: Mutex<Option<(f64, f64)>>,
    max_dirty_rects: usize,
    ended: AtomicBool,
}

impl ReceiverState {
    fn end_once(&self) {
        if !self.ended.swap(true, Ordering::AcqRel) {
            self.sink
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .end(self.display);
        }
    }

    fn handle_sample(&self, sample: &CMSampleBuffer) {
        // Count even skipped callbacks. A gap breaks the reference frame
        // for incremental consumers without affecting delivery counters.
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `sample` is a live buffer for the duration of the callback.
        let (valid, ready) = unsafe { (sample.is_valid(), sample.data_is_ready()) };
        if !valid || !ready {
            self.counters
                .frames_skipped_status
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let attachments = frame_attachments(sample, self.max_dirty_rects);
        // Only `Complete` frames carry new pixels; idle/blank/suspended ones do not.
        if attachments.status != Some(SCFrameStatus::Complete) {
            self.counters
                .frames_skipped_status
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Some(buffer) = (unsafe { sample.image_buffer() }) else {
            self.counters
                .frames_unreadable
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(locked) = LockedPixels::lock(&buffer) else {
            self.counters
                .frames_unreadable
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(pixels) = locked.bytes() else {
            self.counters
                .frames_unreadable
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        let (width, height) = (locked.width, locked.height);
        let bounds = Rect::new(0.0, 0.0, width as f64, height as f64);
        let previous = std::mem::replace(
            &mut *self.last_scale.lock().unwrap_or_else(|e| e.into_inner()),
            attachments.scale,
        );
        let dirty = pixel_damage(
            attachments.dirty,
            bounds,
            self.max_dirty_rects,
            attachments.scale.is_some() && previous == attachments.scale,
        );
        let meta = FrameMeta {
            display_id: self.display,
            sequence,
            width,
            height,
            bytes_per_row: locked.bytes_per_row,
            format: PixelFormat::from_fourcc(locked.format),
            presentation_time: presentation_time(unsafe { sample.presentation_time_stamp() }),
            dirty,
        };
        self.deliver_frame(&meta, pixels);
        // `locked` drops here, after the sink has finished with `pixels`.
    }

    fn deliver_frame(&self, meta: &FrameMeta, pixels: &[u8]) {
        let arrived = Instant::now();
        let mut sink = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        let acquired = Instant::now();
        // A callback already queued by SCK may arrive after the delegate ended
        // the sink. Check under the same lock used by end_once, so no frame can
        // be handed to a consumer after its resources have been retired.
        if self.ended.load(Ordering::Acquire) {
            return;
        }
        match sink.frame(meta, pixels) {
            Ok(()) => self
                .counters
                .frames_delivered
                .fetch_add(1, Ordering::Relaxed),
            Err(_) => self.counters.sink_errors.fetch_add(1, Ordering::Relaxed),
        };
        let finished = Instant::now();
        self.timing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(
                arrived,
                meta.presentation_time,
                acquired.duration_since(arrived),
                finished.duration_since(acquired),
            );
    }

    fn snapshot(&self) -> CounterSnapshot {
        let c = &self.counters;
        CounterSnapshot {
            frames_delivered: c.frames_delivered.load(Ordering::Relaxed),
            frames_skipped_status: c.frames_skipped_status.load(Ordering::Relaxed),
            frames_unreadable: c.frames_unreadable.load(Ordering::Relaxed),
            sink_errors: c.sink_errors.load(Ordering::Relaxed),
            callback_panics: c.callback_panics.load(Ordering::Relaxed),
        }
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and this class implements no `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = ReceiverState]
    struct FrameReceiver;

    unsafe impl NSObjectProtocol for FrameReceiver {}

    unsafe impl SCStreamOutput for FrameReceiver {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output_sample_buffer_of_type(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            let state = self.ivars();
            // A panic must not unwind into ScreenCaptureKit's queue.
            // Dispatch queues need not drain temporary Objective-C objects at
            // each frame. Bound their lifetime to this callback, including panic
            // unwinding; only the sink's owned Rust output may escape.
            if catch_unwind(AssertUnwindSafe(|| {
                autoreleasepool(|_| state.handle_sample(sample_buffer))
            }))
            .is_err()
            {
                state
                    .counters
                    .callback_panics
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    unsafe impl SCStreamDelegate for FrameReceiver {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop_with_error(&self, _stream: &SCStream, error: &NSError) {
            let state = self.ivars();
            let _ = catch_unwind(AssertUnwindSafe(|| {
                autoreleasepool(|_| {
                    let message = error.localizedDescription().to_string();
                    if let Ok(tx) = state.events.lock() {
                        let _ = tx.send(StreamEvent::StoppedByError {
                            display: state.display,
                            message,
                        });
                    }
                    state.end_once();
                })
            }));
        }
    }
);

impl FrameReceiver {
    fn new(state: ReceiverState) -> Retained<Self> {
        let this = Self::alloc().set_ivars(state);
        // SAFETY: NSObject's `init` takes no arguments and cannot fail.
        unsafe { msg_send![super(this), init] }
    }
}

// ---- frame attachments -------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum DirtyInfo {
    Absent,
    Unparseable,
    Rects(Vec<Rect>),
}

struct Attachments {
    scale: Option<(f64, f64)>,
    status: Option<SCFrameStatus>,
    dirty: DirtyInfo,
}

fn frame_attachments(sample: &CMSampleBuffer, max_dirty_rects: usize) -> Attachments {
    let absent = Attachments {
        scale: None,
        status: None,
        dirty: DirtyInfo::Absent,
    };
    // SAFETY: documented to return an array of per-sample attachment dictionaries (or NULL).
    let Some(array) = (unsafe { sample.sample_attachments_array(false) }) else {
        return absent;
    };
    // CFArray and NSArray are toll-free bridged; each element is a CFDictionary/NSDictionary.
    let array: &NSArray<NSDictionary<NSString, AnyObject>> = unsafe {
        &*(&*array as *const CFArray as *const NSArray<NSDictionary<NSString, AnyObject>>)
    };
    let Some(info) = array.firstObject() else {
        return absent;
    };

    let status = unsafe { info.objectForKey(SCStreamFrameInfoStatus) }
        .and_then(|v| v.downcast::<NSNumber>().ok())
        .map(|n| SCFrameStatus(n.integerValue()));

    // Dirty rectangles are already in pixels. A changed display or
    // content scale invalidates the previous pixel mapping, even at the
    // same output dimensions.
    let number = |key: &NSString| {
        info.objectForKey(key)
            .and_then(|v| v.downcast::<NSNumber>().ok())
            .map(|n| n.doubleValue())
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    // SAFETY: these framework keys are available with SCStream.
    let scale =
        unsafe { number(SCStreamFrameInfoScaleFactor).zip(number(SCStreamFrameInfoContentScale)) };
    let dirty = match unsafe { info.objectForKey(SCStreamFrameInfoDirtyRects) } {
        None => DirtyInfo::Absent,
        Some(value) => match value.downcast::<NSArray<AnyObject>>() {
            Err(_) => DirtyInfo::Unparseable,
            Ok(list) => bounded_dirty_rects(
                (0..list.count()).map(|index| attachment_rect(&list.objectAtIndex(index))),
                max_dirty_rects,
            ),
        },
    };
    Attachments {
        status,
        dirty,
        scale,
    }
}

fn attachment_rect(value: &AnyObject) -> Option<Rect> {
    if let Some(dict) = value.downcast_ref::<NSDictionary>() {
        return rect_from_dictionary(dict);
    }
    let rect = value.downcast_ref::<NSValue>()?.get_rect()?;
    Some(Rect::new(
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height,
    ))
}

fn pixel_damage(dirty: DirtyInfo, bounds: Rect, limit: usize, stable_scale: bool) -> DirtyRegion {
    match dirty {
        DirtyInfo::Absent => DirtyRegion::default(),
        // Validate the whole list before the generic normalizer can clip
        // or discard a bad entry and turn unknown damage into a partial hint.
        DirtyInfo::Rects(rects)
            if stable_scale
                && rects.iter().all(|r| {
                    r.is_valid()
                        && r.x >= 0.0
                        && r.y >= 0.0
                        && r.right() <= bounds.width
                        && r.bottom() <= bounds.height
                        && r.right() > r.x
                        && r.bottom() > r.y
                }) =>
        {
            DirtyRegion::from_rects(rects, bounds, limit)
        }
        _ => DirtyRegion::full(bounds),
    }
}

// Apply the capture policy before allocating or interpreting a potentially
// large attachment list. Exceeding it means unknown damage, never omitted damage.
fn bounded_dirty_rects(
    rects: impl ExactSizeIterator<Item = Option<Rect>>,
    max_dirty_rects: usize,
) -> DirtyInfo {
    if rects.len() > max_dirty_rects.max(1) {
        return DirtyInfo::Unparseable;
    }
    match rects.collect::<Option<Vec<_>>>() {
        Some(rects) => DirtyInfo::Rects(rects),
        None => DirtyInfo::Unparseable,
    }
}

/// Reads a `CGRect` dictionary representation (`X`, `Y`, `Width`, `Height`).
fn rect_from_dictionary(dict: &NSDictionary) -> Option<Rect> {
    let get = |key: &str| -> Option<f64> {
        let key = NSString::from_str(key);
        let value = dict.objectForKey(&key)?;
        Some(value.downcast::<NSNumber>().ok()?.doubleValue())
    };
    Some(Rect::new(
        get("X")?,
        get("Y")?,
        get("Width")?,
        get("Height")?,
    ))
}

fn presentation_time(t: CMTime) -> Option<Duration> {
    const VALID: u32 = 1;
    let valid = t.flags.0 & VALID != 0;
    if !valid || t.timescale <= 0 || t.value < 0 {
        return None;
    }
    Some(Duration::from_secs_f64(
        t.value as f64 / f64::from(t.timescale),
    ))
}

// ---- pixel buffer lock guard ---------------------------------------------------------------------

/// A read-only lock on a pixel buffer's base address, released on drop.
struct LockedPixels {
    buffer: objc2_core_foundation::CFRetained<CVPixelBuffer>,
    width: usize,
    height: usize,
    bytes_per_row: usize,
    format: u32,
}

impl LockedPixels {
    fn lock(buffer: &objc2_core_foundation::CFRetained<CVPixelBuffer>) -> Option<Self> {
        let flags = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: `buffer` is a valid pixel buffer; the matching unlock is in `Drop`.
        let status = unsafe { objc2_core_video::CVPixelBufferLockBaseAddress(buffer, flags) };
        if status != kCVReturnSuccess {
            return None;
        }
        Some(Self {
            width: objc2_core_video::CVPixelBufferGetWidth(buffer),
            height: objc2_core_video::CVPixelBufferGetHeight(buffer),
            bytes_per_row: objc2_core_video::CVPixelBufferGetBytesPerRow(buffer),
            format: objc2_core_video::CVPixelBufferGetPixelFormatType(buffer),
            buffer: buffer.clone(),
        })
    }

    /// The whole image as bytes. `None` for planar formats, whose base address is not a single
    /// contiguous plane, or when the size would overflow.
    fn bytes(&self) -> Option<&[u8]> {
        if objc2_core_video::CVPixelBufferIsPlanar(&self.buffer) {
            return None;
        }
        let base = objc2_core_video::CVPixelBufferGetBaseAddress(&self.buffer);
        let len = packed_byte_len(
            self.bytes_per_row,
            self.height,
            objc2_core_video::CVPixelBufferGetDataSize(&self.buffer),
        )?;
        let base = NonNull::new(base.cast::<u8>())?;
        // SAFETY: the buffer is locked until `self` drops, so `base` points to at least
        // `bytes_per_row * height` readable bytes for a non-planar format.
        Some(unsafe { std::slice::from_raw_parts(base.as_ptr(), len) })
    }
}

/// Validate the native size facts before constructing a Rust slice. Rust slices
/// cannot span more than isize::MAX bytes even when usize multiplication fits.
fn packed_byte_len(stride: usize, height: usize, available: usize) -> Option<usize> {
    let len = stride.checked_mul(height)?;
    (len <= isize::MAX as usize && len <= available).then_some(len)
}

impl Drop for LockedPixels {
    fn drop(&mut self) {
        // SAFETY: balances the successful lock in `lock` with identical flags.
        unsafe {
            objc2_core_video::CVPixelBufferUnlockBaseAddress(
                &self.buffer,
                CVPixelBufferLockFlags::ReadOnly,
            );
        }
    }
}

// ---- thread hand-off ------------------------------------------------------------------------------

/// Moves a retained Objective-C object between threads once, with no concurrent use.
struct HandOff<T>(Retained<T>);
// SAFETY: used only to pass an object from a completion handler to the waiting thread, which
// becomes its sole user; the sending thread keeps no reference.
unsafe impl<T> Send for HandOff<T> {}

fn error_text(err: *mut NSError) -> String {
    NonNull::new(err)
        .map(|e| unsafe { e.as_ref() }.localizedDescription().to_string())
        .unwrap_or_else(|| "unknown error".to_string())
}

/// Await one existing asynchronous request. Only the main-thread caller pumps
/// its run loop; background callers keep the ordinary channel wait. Finished or
/// stopped run loops fall back to a bounded channel wait rather than spinning.
fn wait_reply<T>(rx: &Receiver<T>, timeout: Duration) -> Result<T, mpsc::RecvTimeoutError> {
    if objc2::MainThreadMarker::new().is_none() {
        return wait_reply_with(rx, timeout, None);
    }
    let mut pump = |slice: Duration| {
        let result =
            CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, slice.as_secs_f64(), true);
        result != CFRunLoopRunResult::Finished && result != CFRunLoopRunResult::Stopped
    };
    wait_reply_with(rx, timeout, Some(&mut pump))
}
fn wait_reply_with<T>(
    rx: &Receiver<T>,
    timeout: Duration,
    mut pump: Option<&mut dyn FnMut(Duration) -> bool>,
) -> Result<T, mpsc::RecvTimeoutError> {
    use mpsc::{RecvTimeoutError, TryRecvError};
    let Some(pump) = pump.as_mut() else {
        return rx.recv_timeout(timeout);
    };
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(RecvTimeoutError::Timeout)?;
    loop {
        match rx.try_recv() {
            Ok(reply) => return Ok(reply),
            Err(TryRecvError::Disconnected) => return Err(RecvTimeoutError::Disconnected),
            Err(TryRecvError::Empty) => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RecvTimeoutError::Timeout);
        }
        let slice = remaining.min(Duration::from_millis(10));
        let running = pump(slice);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RecvTimeoutError::Timeout);
        }
        if !running {
            match rx.recv_timeout(remaining.min(slice)) {
                Ok(reply) => return Ok(reply),
                Err(RecvTimeoutError::Disconnected) => return Err(RecvTimeoutError::Disconnected),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// Finds the capturable display with `id`. Needs Screen Recording permission.
fn find_display(id: DisplayId, timeout: Duration) -> Result<Retained<SCDisplay>, CaptureError> {
    let (tx, rx) = mpsc::channel::<Result<Option<HandOff<SCDisplay>>, String>>();
    let block = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = match NonNull::new(content) {
                Some(content) => {
                    let content = unsafe { content.as_ref() };
                    let displays = unsafe { content.displays() };
                    let found = displays.iter().find(|d| unsafe { d.displayID() } == id);
                    Ok(found.map(HandOff))
                }
                None => Err(error_text(error)),
            };
            let _ = tx.send(result);
        },
    );
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    match wait_reply(&rx, timeout) {
        Ok(Ok(Some(HandOff(d)))) => Ok(d),
        Ok(Ok(None)) => Err(CaptureError::DisplayNotFound(id)),
        Ok(Err(message)) => Err(CaptureError::ContentQuery(message)),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(CaptureError::ContentQuery(format!(
            "no reply within {timeout:?}; query remains unresolved"
        ))),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(CaptureError::ContentQuery(
            "inventory completion channel disconnected without a reply".into(),
        )),
    }
}

/// Fresh ScreenCaptureKit inventory, independent of CoreGraphics' cached mode
/// lookup. Query failures remain errors; only a successful absent result is false.
pub fn display_is_capturable(id: DisplayId, timeout: Duration) -> Result<bool, CaptureError> {
    match find_display(id, timeout) {
        Ok(_) => Ok(true),
        Err(CaptureError::DisplayNotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

fn wait_completion(
    timeout: Duration,
    start: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>),
) -> Option<Result<(), String>> {
    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let block = RcBlock::new(move |error: *mut NSError| {
        let _ = tx.send(if error.is_null() {
            Ok(())
        } else {
            Err(error_text(error))
        });
    });
    start(&block);
    match wait_reply(&rx, timeout) {
        Ok(reply) => Some(reply),
        Err(mpsc::RecvTimeoutError::Timeout) => None,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Some(Err("completion channel disconnected without a reply".into()))
        }
    }
}

// ---- session -------------------------------------------------------------------------------------

/// A running capture of one display. Stop it with [`CaptureSession::stop_with_timeout`].
pub struct CaptureSession {
    display: DisplayId,
    size: (usize, usize),
    stop_timeout: Duration,
    stream: Retained<SCStream>,
    receiver: Retained<FrameReceiver>,
    _queue: DispatchRetained<DispatchQueue>,
    stopped: bool,
}

/// A failed stop. The session is returned because the stream may still be running.
pub struct StopFailure {
    pub session: CaptureSession,
    pub error: CaptureError,
}

impl std::fmt::Debug for StopFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StopFailure")
            .field("display", &self.session.display)
            .field("error", &self.error)
            .finish()
    }
}

/// Start failure that preserves a stream once asynchronous start was issued.
/// Keep the returned session and its display source until stop is confirmed.
pub struct StartFailure {
    pub session: Option<CaptureSession>,
    pub error: CaptureError,
}
impl From<CaptureError> for StartFailure {
    fn from(error: CaptureError) -> Self {
        Self {
            session: None,
            error,
        }
    }
}
impl std::fmt::Debug for StartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartFailure")
            .field("display", &self.session.as_ref().map(|s| s.display))
            .field("error", &self.error)
            .finish()
    }
}

/// Read existing authorization without requesting a permission prompt.
pub fn has_screen_recording_access() -> bool {
    objc2_core_graphics::CGPreflightScreenCaptureAccess()
}

/// Request authorization only from an explicit access action. Launch,
/// Start and automatic retries use the read-only preflight.
pub fn request_screen_recording_access() -> bool {
    objc2_core_graphics::CGRequestScreenCaptureAccess()
}

impl CaptureSession {
    /// Starts capturing `display` into `sink`. Stream stops that were not requested are
    /// reported on `events`.
    pub fn start(
        display: DisplayId,
        config: &CaptureConfig,
        sink: Box<dyn FrameSink>,
        events: Sender<StreamEvent>,
    ) -> Result<Self, CaptureError> {
        Self::start_owned(display, config, sink, events).map_err(|mut failure| {
            if let Some(mut session) = failure.session.take() {
                session.discard();
            }
            failure.error
        })
    }

    /// Starts capture while returning ownership after a late/error start reply.
    /// The legacy `start` adapter retains its best-effort-discard behavior.
    pub fn start_owned(
        display: DisplayId,
        config: &CaptureConfig,
        sink: Box<dyn FrameSink>,
        events: Sender<StreamEvent>,
    ) -> Result<Self, StartFailure> {
        let frame_interval = config.frame_rate.minimum_interval()?;
        let sc_display = find_display(display, config.start_timeout)?;
        let size = config
            .size
            .or_else(|| display_info(display).pixel_size)
            .ok_or(CaptureError::DisplayNotFound(display))?;

        let receiver = FrameReceiver::new(ReceiverState {
            display,
            sink: Mutex::new(sink),
            events: Mutex::new(events),
            counters: Counters::default(),
            timing: Mutex::new(timing::Tracker::default()),
            sequence: AtomicU64::new(0),
            last_scale: Mutex::new(None),
            max_dirty_rects: config.max_dirty_rects,
            ended: AtomicBool::new(false),
        });

        // SAFETY: all objects are created, configured and attached on this thread before use.
        let (stream, queue) = unsafe {
            let no_windows = NSArray::<SCWindow>::new();
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &sc_display,
                &no_windows,
            );
            let stream_config = SCStreamConfiguration::new();
            stream_config.setWidth(size.0);
            stream_config.setHeight(size.1);
            stream_config.setMinimumFrameInterval(frame_interval);
            stream_config.setPixelFormat(PixelFormat::BGRA_FOURCC);
            stream_config.setQueueDepth(config.queue_depth.clamp(3, 8));
            stream_config.setShowsCursor(config.show_cursor);

            let delegate = ProtocolObject::from_ref(&*receiver);
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &stream_config,
                Some(delegate),
            );
            let queue =
                crate::frame_scheduling::capture_queue(&format!("dockcap.frames.{display}"));
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*receiver),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| CaptureError::AttachOutput(e.localizedDescription().to_string()))?;
            (stream, queue)
        };

        let session = Self {
            display,
            size,
            stop_timeout: config.stop_timeout,
            stream,
            receiver,
            _queue: queue,
            stopped: false,
        };
        session
            .receiver
            .ivars()
            .sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin(display);

        let started = wait_completion(config.start_timeout, |block| unsafe {
            session
                .stream
                .startCaptureWithCompletionHandler(Some(block));
        });
        match started {
            Some(Ok(())) => Ok(session),
            Some(Err(message)) => Err(StartFailure {
                session: Some(session),
                error: CaptureError::Start(message),
            }),
            None => Err(StartFailure {
                session: Some(session),
                error: CaptureError::StartTimeout(config.start_timeout),
            }),
        }
    }

    pub fn display(&self) -> DisplayId {
        self.display
    }

    /// Pixel size this session was configured with.
    pub fn size(&self) -> (usize, usize) {
        self.size
    }

    pub fn counters(&self) -> CounterSnapshot {
        self.receiver.ivars().snapshot()
    }

    /// Consume timing observations since the previous call. One reporting owner
    /// should drain these windows; counters remain cumulative and independent.
    pub fn take_timing(&self) -> TimingSnapshot {
        self.receiver
            .ivars()
            .timing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Stops the stream and waits up to `timeout` for confirmation.
    ///
    /// On timeout or error the session is returned in [`StopFailure`] and remains valid: the
    /// stream may still be running, and the caller can retry or keep holding it.
    pub fn stop_with_timeout(mut self, timeout: Duration) -> Result<(), StopFailure> {
        let outcome = wait_completion(timeout, |block| unsafe {
            self.stream.stopCaptureWithCompletionHandler(Some(block));
        });
        match outcome {
            Some(Ok(())) => {
                self.finish();
                Ok(())
            }
            Some(Err(message)) => Err(StopFailure {
                session: self,
                error: CaptureError::Stop(message),
            }),
            None => Err(StopFailure {
                session: self,
                error: CaptureError::StopTimeout(timeout),
            }),
        }
    }

    /// Detaches the receiver and ends the sink. Idempotent.
    fn finish(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        let output = ProtocolObject::from_ref(&*self.receiver);
        // Failure here only means the output was already removed.
        let _ = unsafe {
            self.stream
                .removeStreamOutput_type_error(output, SCStreamOutputType::Screen)
        };
        self.receiver.ivars().end_once();
    }

    /// Best-effort teardown when start did not complete: ask the stream to stop, do not wait.
    fn discard(&mut self) {
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
        self.finish();
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        if !self.stopped {
            self.discard();
        }
    }
}

/// Receiver half for stream events, created alongside the sender handed to sessions.
pub fn event_channel() -> (Sender<StreamEvent>, Receiver<StreamEvent>) {
    mpsc::channel()
}

// ---- supervisor backend -----------------------------------------------------------------------

impl Session for CaptureSession {
    fn display(&self) -> DisplayId {
        self.display
    }

    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn stop(self) -> Result<(), (Self, CaptureError)> {
        let timeout = self.stop_timeout;
        self.stop_with_timeout(timeout)
            .map_err(|f| (f.session, f.error))
    }
}

pub type SinkFactory = Box<dyn FnMut(DisplayId) -> Box<dyn FrameSink>>;

/// Real displays and ScreenCaptureKit behind the [`Backend`] trait.
pub struct MacBackend {
    filter: DisplayFilter,
    config: CaptureConfig,
    sinks: SinkFactory,
    events: Sender<StreamEvent>,
}

impl MacBackend {
    pub fn new(
        filter: DisplayFilter,
        config: CaptureConfig,
        sinks: SinkFactory,
        events: Sender<StreamEvent>,
    ) -> Self {
        Self {
            filter,
            config,
            sinks,
            events,
        }
    }
}

impl MacBackend {
    /// Changes which displays are offered. Takes effect at the next reconcile.
    pub fn set_filter(&mut self, filter: DisplayFilter) {
        self.filter = filter;
    }
}

impl Backend for MacBackend {
    type Session = CaptureSession;

    fn targets(&mut self) -> Result<Vec<Target>, String> {
        let infos = crate::display::list_displays().map_err(|e| e.to_string())?;
        Ok(infos
            .into_iter()
            .filter(|d| self.filter.admits(d))
            .map(|d| Target {
                id: d.id,
                pixel_size: self.config.size.or(d.pixel_size),
            })
            .collect())
    }

    fn start(&mut self, target: &Target) -> Result<CaptureSession, CaptureError> {
        let mut config = self.config.clone();
        config.size = target.pixel_size;
        let sink = (self.sinks)(target.id);
        CaptureSession::start(target.id, &config, sink, self.events.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn frame_rate_selection_is_explicit_and_rejects_invalid_caps_before_capture() {
        for (rate, value, timescale) in [
            (FrameRate::DisplayRefresh, 0, 1),
            (FrameRate::Capped(30), 1, 30),
            (FrameRate::Capped(60), 1, 60),
            (FrameRate::Capped(120), 1, 120),
        ] {
            let interval = rate.minimum_interval().unwrap();
            let actual_value = interval.value;
            let actual_timescale = interval.timescale;
            assert_eq!(actual_value, value);
            assert_eq!(actual_timescale, timescale);
        }
        for fps in [0, i32::MAX as u32 + 1, u32::MAX] {
            assert!(matches!(
                FrameRate::Capped(fps).minimum_interval(),
                Err(CaptureError::InvalidConfiguration(_))
            ));
        }
    }

    #[test]
    fn packed_pixel_slice_requires_valid_allocation_and_pointer_offset_range() {
        assert_eq!(packed_byte_len(256, 4, 2048), Some(1024));
        assert_eq!(packed_byte_len(256, 4, 1023), None);
        assert_eq!(packed_byte_len(usize::MAX, 2, usize::MAX), None);
        assert_eq!(
            packed_byte_len(isize::MAX as usize + 1, 1, usize::MAX),
            None
        );
        assert_eq!(packed_byte_len(0, 4, 0), Some(0));
    }

    #[test]
    fn sink_end_waits_for_in_flight_frame_and_rejects_late_callbacks() {
        struct OrderedSink {
            calls: Arc<Mutex<Vec<&'static str>>>,
            entered: Sender<()>,
            release: Receiver<()>,
        }
        impl FrameSink for OrderedSink {
            fn frame(&mut self, _: &FrameMeta, _: &[u8]) -> Result<(), crate::error::SinkError> {
                self.calls.lock().unwrap().push("frame");
                self.entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                self.calls.lock().unwrap().push("frame done");
                Ok(())
            }
            fn end(&mut self, _: DisplayId) {
                self.calls.lock().unwrap().push("end");
            }
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (entered, entered_rx) = mpsc::channel();
        let (release_tx, release) = mpsc::channel();
        let (events, _) = event_channel();
        let state = Arc::new(ReceiverState {
            display: 1,
            sink: Mutex::new(Box::new(OrderedSink {
                calls: calls.clone(),
                entered,
                release,
            })),
            events: Mutex::new(events),
            counters: Counters::default(),
            timing: Mutex::new(timing::Tracker::default()),
            sequence: AtomicU64::new(0),
            last_scale: Mutex::new(None),
            max_dirty_rects: 16,
            ended: AtomicBool::new(false),
        });
        let meta = FrameMeta {
            display_id: 1,
            sequence: 0,
            width: 1,
            height: 1,
            bytes_per_row: 4,
            format: PixelFormat::Bgra8,
            presentation_time: None,
            dirty: DirtyRegion::default(),
        };
        std::thread::scope(|scope| {
            scope.spawn(|| state.deliver_frame(&meta, &[0; 4]));
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let ending = scope.spawn(|| state.end_once());
            release_tx.send(()).unwrap();
            ending.join().unwrap();
        });
        // A queued callback after successful stop must not touch a retired sink.
        state.deliver_frame(&meta, &[0; 4]);
        state.end_once();
        assert_eq!(*calls.lock().unwrap(), ["frame", "frame done", "end"]);
        assert_eq!(state.snapshot().frames_delivered, 1);
    }

    #[test]
    fn typed_rectangles_are_checked_and_bad_or_rescaled_lists_force_full_damage() {
        let value = NSValue::new(objc2_foundation::NSRect::new(
            objc2_foundation::NSPoint::new(10.25, 1.0),
            objc2_foundation::NSSize::new(5.5, 12.0),
        ));
        let rect = Rect::new(10.25, 1., 5.5, 12.);
        assert_eq!(attachment_rect(&value), Some(rect));
        assert_eq!(attachment_rect(&NSValue::new(4i32)), None);
        let bounds = Rect::new(0., 0., 128., 64.);
        assert_eq!(
            pixel_damage(DirtyInfo::Rects(vec![rect]), bounds, 16, true).rects(),
            &[rect]
        );
        assert_eq!(
            pixel_damage(DirtyInfo::Rects(vec![rect]), bounds, 16, false).rects(),
            &[bounds]
        );
        for bad in [
            Rect::new(f64::NAN, 0., 1., 1.),
            Rect::new(127., 0., 2., 1.),
            Rect::new(1., 1., -1., 1.),
        ] {
            assert_eq!(
                pixel_damage(DirtyInfo::Rects(vec![rect, bad]), bounds, 16, true).rects(),
                &[bounds]
            );
        }
    }

    #[test]
    fn oversized_dirty_attachments_fall_back_before_parsing() {
        let rects = (0..17).map(|_| panic!("oversized attachments must not be parsed"));
        assert_eq!(bounded_dirty_rects(rects, 16), DirtyInfo::Unparseable);
    }

    #[test]
    fn bounded_dirty_attachments_preserve_empty_valid_and_malformed_inputs() {
        let rect = Rect::new(1.0, 2.0, 3.0, 4.0);
        assert_eq!(
            bounded_dirty_rects([Some(rect), Some(rect)].into_iter(), 2),
            DirtyInfo::Rects(vec![rect, rect])
        );
        assert_eq!(
            bounded_dirty_rects([Some(rect), None].into_iter(), 2),
            DirtyInfo::Unparseable
        );
        assert_eq!(
            bounded_dirty_rects(std::iter::empty(), 0),
            DirtyInfo::Rects(Vec::new())
        );
        assert_eq!(
            bounded_dirty_rects([Some(rect)].into_iter(), 0),
            DirtyInfo::Rects(vec![rect])
        );
    }
    #[test]
    fn asynchronous_reply_progresses_by_pumping_the_same_request() {
        let (tx, rx) = mpsc::channel();
        // A single issued request owns this callback sender; a second pump
        // would attempt to invoke the consumed one-shot callback and fail.
        let mut callback = Some(tx);
        let mut pumps = 0;
        let mut pump = |_slice| {
            pumps += 1;
            callback
                .take()
                .unwrap()
                .send(Ok::<_, String>(None::<()>))
                .unwrap();
            true
        };
        assert_eq!(
            wait_reply_with(&rx, Duration::from_secs(1), Some(&mut pump)),
            Ok(Ok(None))
        );
        assert_eq!(pumps, 1);
    }
    #[test]
    fn finished_run_loop_waits_under_one_deadline_and_preserves_late_reply_ownership() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;
        struct Reply(Arc<AtomicUsize>);
        impl Drop for Reply {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let (tx, rx) = mpsc::channel::<Reply>();
        let mut pumps = 0;
        let mut finished = |_slice| {
            pumps += 1;
            false
        };
        assert!(matches!(
            wait_reply_with(&rx, Duration::from_millis(10), Some(&mut finished)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(
            pumps <= 2,
            "finished run loop must block instead of spinning"
        );
        drop(rx);
        let drops = Arc::new(AtomicUsize::new(0));
        let late = tx.send(Reply(Arc::clone(&drops)));
        assert!(late.is_err());
        drop(late);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn disconnected_completion_and_callback_error_remain_distinct_from_timeout() {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        drop(tx);
        let mut pump = |_slice| panic!("disconnected reply needs no pump");
        assert_eq!(
            wait_reply_with(&rx, Duration::from_secs(1), Some(&mut pump)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        let (tx, rx) = mpsc::channel();
        tx.send(Err::<(), _>("query denied".to_owned())).unwrap();
        assert_eq!(
            wait_reply_with(&rx, Duration::ZERO, None),
            Ok(Err("query denied".into()))
        );
    }
    #[test]
    fn background_channel_wait_receives_reply_without_a_run_loop() {
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(42).unwrap();
        });
        assert_eq!(wait_reply_with(&rx, Duration::from_secs(1), None), Ok(42));
        worker.join().unwrap();
    }
}
