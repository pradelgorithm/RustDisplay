//! Display discovery and reconfiguration events through CoreGraphics (macOS only).
//!
//! Values the OS reports as "unknown" are surfaced as `None` rather than sentinel numbers.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Mutex;
use std::time::Duration;

use std::ptr::NonNull;

use objc2_core_foundation::{kCFRunLoopDefaultMode, CFRetained, CFRunLoop, CFUUID};
use objc2_core_graphics as cg;
use objc2_core_graphics::{
    CGDisplayChangeSummaryFlags, CGDisplayCopyDisplayMode, CGDisplayMode,
    CGDisplayRegisterReconfigurationCallback, CGDisplayRemoveReconfigurationCallback, CGError,
    CGGetOnlineDisplayList,
};

use crate::change::{self, DisplayChange};
use crate::error::DisplayError;
use crate::geometry::Rect;
use crate::topology::derive_pixel_size;
pub use crate::topology::DisplayInfo;

pub use crate::DisplayId;

/// `kCGNullDirectDisplay`: returned by `CGDisplayMirrorsDisplay` when a display mirrors nothing.
const NULL_DISPLAY: DisplayId = 0;
/// Documented "unknown" value for vendor and model numbers.
const UNKNOWN_NUMBER: u32 = 0xFFFF_FFFF;
/// Upper bound on displays we are willing to enumerate. CoreGraphics itself has no fixed limit;
/// this keeps allocation bounded if the OS ever reports an absurd count.
const MAX_DISPLAYS: usize = 256;

fn known(n: u32) -> Option<u32> {
    (n != UNKNOWN_NUMBER).then_some(n)
}

/// The display UUID, which stays the same across reconnects while `CGDirectDisplayID` may not.
fn display_uuid(id: DisplayId) -> Option<String> {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        // Returns a +1 retained CFUUID, or NULL for an unknown display.
        fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *mut CFUUID;
    }
    let raw = NonNull::new(unsafe { CGDisplayCreateUUIDFromDisplayID(id) })?;
    // SAFETY: "Create" rule: we own one reference, which `CFRetained` releases on drop.
    let uuid = unsafe { CFRetained::from_raw(raw) };
    CFUUID::new_string(None, Some(&uuid)).map(|s| s.to_string())
}

/// Facts about one display. Never fails: anything the OS cannot report becomes `None`.
pub fn display_info(id: DisplayId) -> DisplayInfo {
    let b = cg::CGDisplayBounds(id);
    let bounds = Rect::new(b.origin.x, b.origin.y, b.size.width, b.size.height);
    let (pixel_size, refresh_hz) = match CGDisplayCopyDisplayMode(id) {
        Some(mode) => {
            let m: Option<&CGDisplayMode> = Some(&mode);
            let hz = CGDisplayMode::refresh_rate(m);
            let pixels = (
                CGDisplayMode::pixel_width(m),
                CGDisplayMode::pixel_height(m),
            );
            let points = (CGDisplayMode::width(m), CGDisplayMode::height(m));
            (
                derive_pixel_size(&bounds, pixels, points),
                (hz > 0.0).then_some(hz),
            )
        }
        None => (None, None),
    };
    let mirrored = cg::CGDisplayMirrorsDisplay(id);
    DisplayInfo {
        id,
        uuid: display_uuid(id),
        bounds,
        pixel_size,
        refresh_hz,
        rotation_degrees: cg::CGDisplayRotation(id),
        is_main: cg::CGDisplayIsMain(id),
        is_builtin: cg::CGDisplayIsBuiltin(id),
        is_active: cg::CGDisplayIsActive(id),
        is_asleep: cg::CGDisplayIsAsleep(id),
        mirrors: (mirrored != NULL_DISPLAY).then_some(mirrored),
        vendor: known(cg::CGDisplayVendorNumber(id)),
        model: known(cg::CGDisplayModelNumber(id)),
        serial: known(cg::CGDisplaySerialNumber(id)),
        unit: cg::CGDisplayUnitNumber(id),
    }
}

/// Identifiers of every online display, including mirrored and asleep ones.
pub fn online_display_ids() -> Result<Vec<DisplayId>, DisplayError> {
    let mut capacity = 16usize;
    loop {
        let mut ids = vec![0 as DisplayId; capacity];
        let mut count: u32 = 0;
        // SAFETY: `ids` has `capacity` elements, and `count` is a valid out-pointer.
        let status =
            unsafe { CGGetOnlineDisplayList(capacity as u32, ids.as_mut_ptr(), &mut count) };
        if status != CGError::Success {
            return Err(DisplayError::CoreGraphics {
                call: "CGGetOnlineDisplayList",
                code: status.0,
            });
        }
        let count = count as usize;
        if count <= capacity {
            ids.truncate(count);
            return Ok(ids);
        }
        if count > MAX_DISPLAYS {
            return Err(DisplayError::CoreGraphics {
                call: "CGGetOnlineDisplayList (count exceeds limit)",
                code: count as i32,
            });
        }
        capacity = count;
    }
}

pub fn list_displays() -> Result<Vec<DisplayInfo>, DisplayError> {
    Ok(online_display_ids()?
        .into_iter()
        .map(display_info)
        .collect())
}

/// Coalesced changes since the previous drain. `display == 0` marks overflow:
/// flags are retained but individual display identities were not all retained.
/// Consumers must refresh topology rather than treat this as an event history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayEvent {
    pub display: DisplayId,
    /// Known changes decoded from `raw_flags`. Can be empty when only unknown bits are set.
    pub changes: Vec<DisplayChange>,
    pub raw_flags: u32,
}

#[derive(Default)]
struct PendingChanges {
    displays: BTreeMap<DisplayId, u32>,
    overflow: Option<u32>,
}
impl PendingChanges {
    fn note(&mut self, display: DisplayId, flags: u32) {
        if let Some(previous) = self.displays.get_mut(&display) {
            *previous |= flags;
        } else if self.displays.len() < MAX_DISPLAYS {
            self.displays.insert(display, flags);
        } else {
            *self.overflow.get_or_insert(0) |= flags;
        }
    }
    fn drain(&mut self) -> Vec<DisplayEvent> {
        let mut events =
            Vec::with_capacity(self.displays.len() + usize::from(self.overflow.is_some()));
        for (display, raw_flags) in std::mem::take(&mut self.displays) {
            events.push(DisplayEvent {
                display,
                changes: change::classify(raw_flags),
                raw_flags,
            });
        }
        if let Some(raw_flags) = self.overflow.take() {
            events.push(DisplayEvent {
                display: 0,
                changes: change::classify(raw_flags),
                raw_flags,
            });
        }
        events
    }
}
type CallbackState = Mutex<PendingChanges>;

unsafe extern "C-unwind" fn reconfiguration_callback(
    display: DisplayId,
    flags: CGDisplayChangeSummaryFlags,
    user_info: *mut c_void,
) {
    if user_info.is_null() || change::is_begin(flags.0) {
        return;
    }
    // SAFETY: `user_info` is the pointer registered by `DisplayMonitor::new`, which keeps
    // the bounded mailbox alive until the callback is removed successfully.
    let state = unsafe { &*(user_info as *const CallbackState) };
    // Unwinding into CoreGraphics would be undefined behaviour; nothing here should panic.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note(display, flags.0);
    }));
}

/// Registers for display reconfiguration events and owns the callback state.
///
/// CoreGraphics delivers events through the run loop of the registering thread, so the
/// thread that created the monitor must call [`DisplayMonitor::pump`] for events to arrive.
pub struct DisplayMonitor {
    state: *mut CallbackState,
}

impl DisplayMonitor {
    pub fn new() -> Result<Self, DisplayError> {
        let state = Box::into_raw(Box::new(CallbackState::default()));
        // SAFETY: the callback is `extern "C-unwind"` with the documented signature, and
        // `state` stays valid until `Drop` removes the callback.
        let status = unsafe {
            CGDisplayRegisterReconfigurationCallback(Some(reconfiguration_callback), state.cast())
        };
        if status != CGError::Success {
            // Registration failed, so CoreGraphics holds no reference to `state`.
            drop(unsafe { Box::from_raw(state) });
            return Err(DisplayError::CoreGraphics {
                call: "CGDisplayRegisterReconfigurationCallback",
                code: status.0,
            });
        }
        Ok(Self { state })
    }

    /// Runs this thread's run loop for up to `timeout` so pending notifications are delivered.
    pub fn pump(&self, timeout: Duration) {
        CFRunLoop::run_in_mode(
            unsafe { kCFRunLoopDefaultMode },
            timeout.as_secs_f64(),
            true,
        );
    }

    /// Drain bounded, coalesced changes. Call [`DisplayMonitor::pump`] first.
    /// At most256 individual identities and one overflow notice are retained.
    pub fn try_events(&self) -> impl Iterator<Item = DisplayEvent> {
        let pending = if self.state.is_null() {
            Vec::new()
        } else {
            // SAFETY: registration and this owner keep callback state alive.
            unsafe { &*self.state }
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain()
        };
        pending.into_iter()
    }
    /// Explicit, idempotent cleanup. Failure leaves the callback state owned by
    /// this monitor so its caller can retry while keeping the owner alive.
    pub fn unregister(&mut self) -> Result<(), DisplayError> {
        release_callback(&mut self.state, |state| unsafe {
            CGDisplayRemoveReconfigurationCallback(Some(reconfiguration_callback), state.cast())
        })
    }
}

fn release_callback(
    state: &mut *mut CallbackState,
    remove: impl FnOnce(*mut CallbackState) -> CGError,
) -> Result<(), DisplayError> {
    if state.is_null() {
        return Ok(());
    }
    let status = remove(*state);
    if status != CGError::Success {
        return Err(DisplayError::CoreGraphics {
            call: "CGDisplayRemoveReconfigurationCallback",
            code: status.0,
        });
    }
    // SAFETY: only successful removal releases CoreGraphics' right to call the
    // registered pointer. The owner clears its pointer exactly once.
    drop(unsafe { Box::from_raw(*state) });
    *state = std::ptr::null_mut();
    Ok(())
}
impl Drop for DisplayMonitor {
    fn drop(&mut self) {
        if let Err(error) = self.unregister() {
            // CoreGraphics may still call back. Preserve the bounded mailbox
            // until process teardown instead of freeing registered userdata.
            eprintln!("dockcap: {error}; retaining bounded callback state until process teardown");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_numbers_become_none() {
        assert_eq!(known(UNKNOWN_NUMBER), None);
        assert_eq!(known(0), Some(0));
        assert_eq!(known(0x0610), Some(0x0610));
    }

    #[test]
    fn at_least_one_online_display_with_a_main() {
        // Skipped on headless CI where no display is attached.
        let Ok(infos) = list_displays() else { return };
        if infos.is_empty() {
            return;
        }
        assert!(
            infos.iter().any(|d| d.is_main),
            "no main display in {infos:?}"
        );
        for d in &infos {
            assert!(d.bounds.is_valid(), "invalid bounds for {d:?}");
        }
        let mut ids: Vec<_> = infos.iter().map(|d| d.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), infos.len(), "duplicate display ids");
    }

    #[test]
    fn monitor_registers_and_unregisters_repeatedly() {
        for _ in 0..50 {
            let m = DisplayMonitor::new().expect("register");
            m.pump(Duration::from_millis(1));
            assert!(m.try_events().count() < 1_000);
        }
    }
    #[test]
    fn notification_storm_coalesces_flags_and_bounds_unique_identities() {
        let mut pending = PendingChanges::default();
        for _ in 0..10000 {
            pending.note(1, crate::change::MOVED);
            pending.note(1, crate::change::SET_MODE);
        }
        assert_eq!(pending.displays.len(), 1);
        for id in 2..=10000 {
            pending.note(id, crate::change::ADD);
        }
        assert_eq!(pending.displays.len(), MAX_DISPLAYS);
        pending.note(10001, crate::change::REMOVE);
        let events = pending.drain();
        assert_eq!(events.len(), MAX_DISPLAYS + 1);
        assert_eq!(
            events[0].raw_flags,
            crate::change::MOVED | crate::change::SET_MODE
        );
        let overflow = events.last().unwrap();
        assert_eq!(overflow.display, 0);
        assert_eq!(
            overflow.raw_flags,
            crate::change::ADD | crate::change::REMOVE
        );
        assert!(pending.drain().is_empty());
        pending.note(10001, crate::change::MOVED);
        assert_eq!(pending.drain()[0].display, 10001);
    }
    #[test]
    fn failed_notification_cleanup_retains_owner_until_successful_retry() {
        let mut state = Box::into_raw(Box::new(CallbackState::default()));
        let original = state;
        assert!(release_callback(&mut state, |_| CGError(1000)).is_err());
        assert_eq!(state, original);
        // Failed cleanup leaves userdata valid for a late callback.
        unsafe { &*state }
            .lock()
            .unwrap()
            .note(17, crate::change::MOVED);
        assert_eq!(unsafe { &*state }.lock().unwrap().drain()[0].display, 17);
        release_callback(&mut state, |pointer| {
            assert_eq!(pointer, original);
            CGError::Success
        })
        .unwrap();
        assert!(state.is_null());
        release_callback(&mut state, |_| {
            panic!("already removed callback must not be removed twice")
        })
        .unwrap();
    }
}
