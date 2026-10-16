//! Owned macOS virtual desktop source. Pure Rust Objective-C messaging; no
//! vendor component. These private CoreGraphics interfaces can change across
//! OS releases, so every selector's ABI is checked before object construction.
//!
//! Creating/dropping this object changes the desktop topology. Read-only
//! `check_availability` does not create a display.

use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{
    encode::{EncodeArguments, EncodeReturn},
    msg_send, sel, MainThreadMarker,
};
use objc2_core_foundation::{CGPoint, CGSize};
use objc2_foundation::{NSArray, NSString};
use std::{ffi::CStr, marker::PhantomData, rc::Rc};

mod mode;
pub use mode::configure_owned_mode;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("macOS class {0} is unavailable")]
    Class(&'static str),
    #[error("{class} selector {selector} has an unsupported ABI: {reason}")]
    Abi {
        class: String,
        selector: String,
        reason: String,
    },
    #[error("virtual display must be created on the main thread")]
    Thread,
    #[error("virtual display geometry, refresh, name or serial is invalid")]
    Configuration,
    #[error("CoreGraphics configuration stage {stage} failed ({code})")]
    Topology { stage: &'static str, code: i32 },
    #[error("macOS rejected virtual display stage {0}")]
    Rejected(&'static str),
    #[error("live display identity does not match the caller-owned virtual source")]
    ModeIdentity,
    #[error("fresh virtual display mode inventory unavailable")]
    ModeInventory,
    #[error("requested native virtual display mode is not offered")]
    ModeUnavailable,
    #[error(transparent)]
    Inventory(#[from] crate::error::DisplayError),
}

fn checked(code: objc2_core_graphics::CGError, stage: &'static str) -> Result<(), Error> {
    if code == objc2_core_graphics::CGError::Success {
        Ok(())
    } else {
        Err(Error::Topology {
            stage,
            code: code.0,
        })
    }
}

pub struct Config {
    /// Physical backing pixels. HiDPI exposes half these dimensions in points.
    pub width: u16,
    pub height: u16,
    pub hi_dpi: bool,
    pub refresh_hz: f64,
    /// Stable caller-selected nonzero identity; must be unique per virtual output.
    pub serial: u32,
    pub name: String,
}

fn class(name: &'static CStr, label: &'static str) -> Result<&'static AnyClass, Error> {
    AnyClass::get(name).ok_or(Error::Class(label))
}
fn verify<A: EncodeArguments, R: EncodeReturn>(
    class: &AnyClass,
    selector: Sel,
) -> Result<(), Error> {
    class
        .verify_sel::<A, R>(selector)
        .map_err(|error| Error::Abi {
            class: class.name().to_string_lossy().into_owned(),
            selector: selector.name().to_string_lossy().into_owned(),
            reason: error.to_string(),
        })
}

struct Classes {
    descriptor: &'static AnyClass,
    display: &'static AnyClass,
    settings: &'static AnyClass,
    mode: &'static AnyClass,
}

impl Classes {
    fn checked() -> Result<Self, Error> {
        let descriptor = class(c"CGVirtualDisplayDescriptor", "CGVirtualDisplayDescriptor")?;
        let display = class(c"CGVirtualDisplay", "CGVirtualDisplay")?;
        let settings = class(c"CGVirtualDisplaySettings", "CGVirtualDisplaySettings")?;
        let mode = class(c"CGVirtualDisplayMode", "CGVirtualDisplayMode")?;
        for object in [descriptor, settings] {
            verify::<(), *mut AnyObject>(object.metaclass(), sel!(new))?;
        }
        for object in [display, mode] {
            verify::<(), *mut AnyObject>(object.metaclass(), sel!(alloc))?;
        }
        for selector in [
            sel!(setVendorID:),
            sel!(setProductID:),
            sel!(setSerialNum:),
            sel!(setSerialNumber:),
            sel!(setMaxPixelsWide:),
            sel!(setMaxPixelsHigh:),
        ] {
            verify::<(u32,), ()>(descriptor, selector)?;
        }
        for selector in [sel!(setName:), sel!(setQueue:)] {
            verify::<(&AnyObject,), ()>(descriptor, selector)?;
        }
        verify::<(CGSize,), ()>(descriptor, sel!(setSizeInMillimeters:))?;
        for selector in [
            sel!(setRedPrimary:),
            sel!(setGreenPrimary:),
            sel!(setBluePrimary:),
            sel!(setWhitePoint:),
        ] {
            verify::<(CGPoint,), ()>(descriptor, selector)?;
        }
        verify::<(&AnyObject,), *mut AnyObject>(display, sel!(initWithDescriptor:))?;
        verify::<(&AnyObject,), Bool>(display, sel!(applySettings:))?;
        verify::<(), u32>(display, sel!(displayID))?;
        verify::<(u32,), ()>(settings, sel!(setHiDPI:))?;
        verify::<(u32,), ()>(settings, sel!(setRotation:))?;
        verify::<(&AnyObject,), ()>(settings, sel!(setModes:))?;
        verify::<(u32, u32, f64), *mut AnyObject>(mode, sel!(initWithWidth:height:refreshRate:))?;
        Ok(Self {
            descriptor,
            display,
            settings,
            mode,
        })
    }
}

/// Check classes/signatures without allocating virtual-display objects or
/// changing resolutions, capture permissions or the existing display layout.
pub fn check_availability() -> Result<(), Error> {
    Classes::checked().map(|_| ())
}

/// Main-thread owner of one independently created desktop. Releasing its
/// CoreGraphics object requests removal; physical scanout is a separate driver
/// concern. This owner deliberately cannot move across threads.
pub struct VirtualDisplay {
    _display: Retained<AnyObject>,
    _queue: DispatchRetained<DispatchQueue>,
    id: u32,
    _main_thread: PhantomData<Rc<()>>,
}

impl VirtualDisplay {
    pub fn create(config: &Config) -> Result<Self, Error> {
        let _main = MainThreadMarker::new().ok_or(Error::Thread)?;
        if config.width == 0
            || config.height == 0
            || config.serial == 0
            || config.name.is_empty()
            || !config.refresh_hz.is_finite()
            || config.refresh_hz <= 0.0
            || (config.hi_dpi && (config.width % 2 != 0 || config.height % 2 != 0))
        {
            return Err(Error::Configuration);
        }
        let classes = Classes::checked()?;
        let queue = DispatchQueue::new("dockcap.virtual-display", None);
        let name = NSString::from_str(&config.name);
        // SAFETY: Classes::checked verified every selector's ABI against these
        // exact Rust argument/return types. new/alloc/init follow Objective-C
        // ownership families. All objects are retained on this main thread;
        // dispatch queues on macOS are Objective-C objects and the Rust queue
        // owner outlives the descriptor/display. No existing display is mutated.
        let display = unsafe {
            let descriptor: Option<Retained<AnyObject>> = msg_send![classes.descriptor, new];
            let descriptor = descriptor.ok_or(Error::Rejected("descriptor"))?;
            let queue_object = DispatchRetained::as_ptr(&queue)
                .cast::<AnyObject>()
                .as_ref();
            let _: () = msg_send![&*descriptor,setQueue:queue_object];
            let _: () = msg_send![&*descriptor,setName:&*name];
            let _: () = msg_send![&*descriptor,setVendorID:0x0d0cu32];
            let _: () = msg_send![&*descriptor,setProductID:1u32];
            let _: () = msg_send![&*descriptor,setSerialNum:config.serial];
            let _: () = msg_send![&*descriptor,setSerialNumber:config.serial];
            let _: () = msg_send![&*descriptor,setMaxPixelsWide:u32::from(config.width)];
            let _: () = msg_send![&*descriptor,setMaxPixelsHigh:u32::from(config.height)];
            let size = CGSize::new(
                f64::from(config.width) * 25.4 / 96.0,
                f64::from(config.height) * 25.4 / 96.0,
            );
            let _: () = msg_send![&*descriptor,setSizeInMillimeters:size];
            // sRGB primaries and D65 white; pixels remain ordinary8-bit SDR.
            let _: () = msg_send![&*descriptor,setRedPrimary:CGPoint::new(0.64,0.33)];
            let _: () = msg_send![&*descriptor,setGreenPrimary:CGPoint::new(0.30,0.60)];
            let _: () = msg_send![&*descriptor,setBluePrimary:CGPoint::new(0.15,0.06)];
            let _: () = msg_send![&*descriptor,setWhitePoint:CGPoint::new(0.3127,0.3290)];
            let allocated: Allocated<AnyObject> = msg_send![classes.display, alloc];
            let display: Option<Retained<AnyObject>> =
                msg_send![allocated,initWithDescriptor:&*descriptor];
            let display = display.ok_or(Error::Rejected("display"))?;
            let settings: Option<Retained<AnyObject>> = msg_send![classes.settings, new];
            let settings = settings.ok_or(Error::Rejected("settings"))?;
            let _: () = msg_send![&*settings,setHiDPI:u32::from(config.hi_dpi)];
            let _: () = msg_send![&*settings,setRotation:0u32];
            let allocated: Allocated<AnyObject> = msg_send![classes.mode, alloc];
            let mode: Option<Retained<AnyObject>> = msg_send![allocated,
                initWithWidth:u32::from(config.width), height:u32::from(config.height),
                refreshRate:config.refresh_hz];
            let mode = mode.ok_or(Error::Rejected("mode"))?;
            // Advertise pixel sizes. Current macOS synthesizes the corresponding
            // half-point Retina modes when HiDPI is enabled. Keep a second,
            // aspect-matched size so mode synthesis is not a one-entry special
            // case. Selection still requires exact observed pixels AND points.
            let secondary = if config.hi_dpi {
                let allocated: Allocated<AnyObject> = msg_send![classes.mode, alloc];
                let mode: Option<Retained<AnyObject>> = msg_send![allocated,
                    initWithWidth:u32::from(config.width / 2), height:u32::from(config.height / 2),
                    refreshRate:config.refresh_hz];
                Some(mode.ok_or(Error::Rejected("secondary mode"))?)
            } else {
                None
            };
            let mut mode_refs = vec![&*mode];
            if let Some(mode) = secondary.as_ref() {
                mode_refs.push(&**mode);
            }
            let modes = NSArray::<AnyObject>::from_slice(&mode_refs);
            let _: () = msg_send![&*settings,setModes:&*modes];
            let applied: Bool = msg_send![&*display,applySettings:&*settings];
            if !applied.as_bool() {
                return Err(Error::Rejected("applySettings"));
            }
            display
        };
        // SAFETY: displayID's ABI was checked, and the owned object is live.
        let id: u32 = unsafe { msg_send![&*display, displayID] };
        if id == 0 {
            return Err(Error::Rejected("displayID"));
        }
        Ok(Self {
            _display: display,
            _queue: queue,
            id,
            _main_thread: PhantomData,
        })
    }
    /// Place this owned source beside existing displays and detach only mirrors
    /// involving it. App-only configuration is restored when this process exits.
    pub fn extend_right_of(&self, existing: &[crate::display::DisplayInfo]) -> Result<(), Error> {
        use objc2_core_graphics as cg;
        let right = existing
            .iter()
            .map(|d| d.bounds.x + d.bounds.width)
            .fold(0.0_f64, f64::max)
            .ceil();
        if !right.is_finite() || right > f64::from(i32::MAX) {
            return Err(Error::Configuration);
        }
        // SAFETY: a successful begin owns one configuration handle. Staged
        // failures cancel it; complete consumes it on either success or failure.
        // IDs come from the live owned source and caller's pre-create snapshot.
        unsafe {
            let mut config = std::ptr::null_mut();
            checked(cg::CGBeginDisplayConfiguration(&mut config), "begin")?;
            let staged = (|| {
                checked(
                    cg::CGConfigureDisplayMirrorOfDisplay(config, self.id, 0),
                    "unmirror owned source",
                )?;
                for display in existing {
                    if cg::CGDisplayMirrorsDisplay(display.id) == self.id {
                        checked(
                            cg::CGConfigureDisplayMirrorOfDisplay(config, display.id, 0),
                            "detach owned mirror group",
                        )?;
                    }
                }
                checked(
                    cg::CGConfigureDisplayOrigin(config, self.id, right as i32, 0),
                    "source origin",
                )
            })();
            if let Err(error) = staged {
                let _ = cg::CGCancelDisplayConfiguration(config);
                return Err(error);
            }
            checked(
                cg::CGCompleteDisplayConfiguration(config, cg::CGConfigureOption::ForAppOnly),
                "complete",
            )
        }
    }

    pub fn display_id(&self) -> u32 {
        self.id
    }
}
