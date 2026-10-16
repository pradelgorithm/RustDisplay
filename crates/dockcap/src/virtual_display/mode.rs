//! Fresh-process selection for a virtual source retained by the parent driver.
use super::{checked, Error};
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFRetained};
use objc2_core_graphics as cg;

/// The caller must retain its virtual source until this call completes. A fresh
/// process is required because the creator's CoreGraphics mode cache is stale.
/// Identity checks are prerequisites, not a substitute for the parent's owner.
pub fn configure_owned_mode(
    id: u32,
    serial: u32,
    pixels: (u16, u16),
    logical: (u16, u16),
) -> Result<(), Error> {
    if id == 0 || serial == 0 || pixels.0 == 0 || pixels.1 == 0 || logical.0 == 0 || logical.1 == 0
    {
        return Err(Error::Configuration);
    }
    if cg::CGDisplayIsBuiltin(id)
        || !cg::CGDisplayIsActive(id)
        || cg::CGDisplayVendorNumber(id) != 0x0d0c
        || cg::CGDisplayModelNumber(id) != 1
        || cg::CGDisplaySerialNumber(id) != serial
    {
        return Err(Error::ModeIdentity);
    }
    // SAFETY: the option uses the documented CFString key and CFBoolean value;
    // the API specifies CGDisplayMode array elements. Include alternate scale
    // variants so exact points/pixels selection does not depend on defaults.
    let modes = unsafe {
        let options = CFDictionary::from_slices(
            &[cg::kCGDisplayShowDuplicateLowResolutionModes],
            &[CFBoolean::new(true)],
        );
        cg::CGDisplayCopyAllDisplayModes(id, Some(options.as_opaque()))
            .map(|modes| CFRetained::cast_unchecked::<CFArray<cg::CGDisplayMode>>(modes))
    }
    .ok_or(Error::ModeInventory)?;
    let selected = modes
        .iter()
        .find(|mode| {
            cg::CGDisplayMode::pixel_width(Some(mode)) == usize::from(pixels.0)
                && cg::CGDisplayMode::pixel_height(Some(mode)) == usize::from(pixels.1)
                && cg::CGDisplayMode::width(Some(mode)) == usize::from(logical.0)
                && cg::CGDisplayMode::height(Some(mode)) == usize::from(logical.1)
                && cg::CGDisplayMode::is_usable_for_desktop_gui(Some(mode))
        })
        .ok_or_else(|| {
            for mode in modes.iter().take(32) {
                eprintln!(
                    "offered source mode: logical={}x{} pixels={}x{} gui={} flags={:#x}",
                    cg::CGDisplayMode::width(Some(&mode)),
                    cg::CGDisplayMode::height(Some(&mode)),
                    cg::CGDisplayMode::pixel_width(Some(&mode)),
                    cg::CGDisplayMode::pixel_height(Some(&mode)),
                    cg::CGDisplayMode::is_usable_for_desktop_gui(Some(&mode)),
                    cg::CGDisplayMode::io_flags(Some(&mode))
                );
            }
            Error::ModeUnavailable
        })?;
    let existing = crate::display::list_displays()?;
    for display in &existing {
        for coordinate in [display.bounds.x, display.bounds.y] {
            if !coordinate.is_finite()
                || coordinate < f64::from(i32::MIN)
                || coordinate > f64::from(i32::MAX)
            {
                return Err(Error::Configuration);
            }
        }
    }
    // SAFETY: a successful begin owns the config. Cancel on staged failure;
    // complete consumes it. Preserve pre-existing mirror groups and origins,
    // detach only the owned source. Only its mode changes. ForSession avoids
    // saving permanent preferences or reverting when this short helper exits.
    unsafe {
        let mut config = std::ptr::null_mut();
        checked(
            cg::CGBeginDisplayConfiguration(&mut config),
            "begin native mode",
        )?;
        let staged = (|| {
            checked(
                cg::CGConfigureDisplayWithDisplayMode(config, id, Some(&selected), None),
                "native source mode",
            )?;
            for display in &existing {
                let mirror = display.mirrors.filter(|&other| other != id).unwrap_or(0);
                checked(
                    cg::CGConfigureDisplayMirrorOfDisplay(
                        config,
                        display.id,
                        if display.id == id { 0 } else { mirror },
                    ),
                    "preserve mirror layout",
                )?;
                checked(
                    cg::CGConfigureDisplayOrigin(
                        config,
                        display.id,
                        display.bounds.x as i32,
                        display.bounds.y as i32,
                    ),
                    "preserve display origin",
                )?;
            }
            Ok(())
        })();
        if let Err(error) = staged {
            let _ = cg::CGCancelDisplayConfiguration(config);
            return Err(error);
        }
        checked(
            cg::CGCompleteDisplayConfiguration(config, cg::CGConfigureOption::ForSession),
            "complete native mode",
        )
    }
}
