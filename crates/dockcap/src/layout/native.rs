//! Main-thread origin-only restoration with fresh identity validation.
use super::{Entry, Error, Identity, Profile, Store};
use crate::{display, DisplayInfo};
use objc2_core_graphics as cg;
use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{Duration, Instant},
};

pub struct Binding {
    pub id: u32,
    pub serial: u32,
    pub identity: Identity,
}
pub struct Tracker {
    path: PathBuf,
    store: Store,
    binding: Binding,
    quiet_until: Instant,
    pending: Option<Instant>,
    enabled: bool,
}
fn profile(binding: &Binding) -> Result<(Profile, Vec<(Identity, u32)>), Error> {
    let displays = display::list_displays().map_err(|e| Error::Native(e.to_string()))?;
    profile_from(binding, &displays)
}
fn profile_from(
    binding: &Binding,
    displays: &[DisplayInfo],
) -> Result<(Profile, Vec<(Identity, u32)>), Error> {
    let mut entries = Vec::new();
    let mut runtime = Vec::new();
    let mut uuids = BTreeSet::new();
    let mut owned = false;
    for d in displays.iter().filter(|d| d.is_active) {
        if d.mirrors.is_some() {
            return Err(Error::Native(
                "mirrored topology is not eligible for position restore".into(),
            ));
        }
        let identity = if d.id == binding.id {
            if d.vendor != Some(0x0d0c) || d.model != Some(1) || d.serial != Some(binding.serial) {
                return Err(Error::Invalid);
            }
            owned = true;
            binding.identity.clone()
        } else {
            native_identity(d, &mut uuids)?
        };
        let (x, y, w, h) = coordinates(d)?;
        runtime.push((identity.clone(), d.id));
        entries.push(Entry {
            identity,
            x,
            y,
            width: w,
            height: h,
        });
    }
    if !owned {
        return Err(Error::Invalid);
    }
    Ok((Profile::new(entries)?, runtime))
}
fn native_identity(d: &DisplayInfo, uuids: &mut BTreeSet<String>) -> Result<Identity, Error> {
    if d.vendor == Some(0x0d0c) && d.model == Some(1) || d.mirrors.is_some() {
        return Err(Error::Invalid);
    }
    let uuid = d.uuid.as_deref().ok_or(Error::Invalid)?;
    if !uuids.insert(uuid.to_owned()) {
        return Err(Error::Invalid);
    }
    Identity::native(uuid, d.vendor, d.model, d.serial)
}
fn coordinates(d: &DisplayInfo) -> Result<(i32, i32, u32, u32), Error> {
    let b = d.bounds;
    if [b.x, b.y, b.width, b.height]
        .iter()
        .any(|v| !v.is_finite() || v.fract() != 0.0)
        || b.x < f64::from(i32::MIN)
        || b.x > f64::from(i32::MAX)
        || b.y < f64::from(i32::MIN)
        || b.y > f64::from(i32::MAX)
        || b.width <= 0.0
        || b.width > f64::from(u32::MAX)
        || b.height <= 0.0
        || b.height > f64::from(u32::MAX)
    {
        return Err(Error::Invalid);
    }
    Ok((b.x as i32, b.y as i32, b.width as u32, b.height as u32))
}
impl Tracker {
    pub fn open(path: PathBuf, binding: Binding) -> Result<Self, Error> {
        let store = Store::load(&path)?;
        profile(&binding)?;
        Ok(Self {
            path,
            store,
            binding,
            quiet_until: Instant::now() + Duration::from_secs(3),
            pending: None,
            enabled: false,
        })
    }
    /// Return false when no exact topology is saved. Caller may then position
    /// only the newly created virtual source beside the existing desktop.
    pub fn restore(&mut self) -> Result<bool, Error> {
        let (current, runtime) = profile(&self.binding)?;
        let Some(saved) = self.store.find(&current).cloned() else {
            return Ok(false);
        };
        if saved != current {
            // Re-read immediately before the atomic transaction. Runtime IDs
            // alone are never accepted as identity or applicability proof.
            let (fresh, fresh_runtime) = profile(&self.binding)?;
            if fresh != current || fresh_runtime != runtime {
                return Err(Error::Invalid);
            }
            unsafe {
                let mut config = std::ptr::null_mut();
                check(cg::CGBeginDisplayConfiguration(&mut config))?;
                for entry in &saved.entries {
                    let id = runtime
                        .iter()
                        .find(|(identity, _)| identity == &entry.identity)
                        .ok_or(Error::Invalid)?
                        .1;
                    if let Err(error) =
                        check(cg::CGConfigureDisplayOrigin(config, id, entry.x, entry.y))
                    {
                        let _ = cg::CGCancelDisplayConfiguration(config);
                        return Err(error);
                    }
                }
                check(cg::CGCompleteDisplayConfiguration(
                    config,
                    cg::CGConfigureOption::ForSession,
                ))?;
            }
            if profile(&self.binding)?.0 != saved {
                return Err(Error::Native(
                    "restored positions did not match saved layout".into(),
                ));
            }
        }
        Ok(true)
    }
    /// Establish the final post-startup baseline. A known saved layout cannot
    /// be replaced by automatic temporary positions during bootstrap.
    pub fn arm(&mut self) -> Result<(), Error> {
        let baseline = profile(&self.binding)?.0;
        self.store.save(&self.path, baseline, false)?;
        self.enabled = true;
        self.quiet_until = Instant::now() + Duration::from_secs(3);
        self.pending = None;
        Ok(())
    }
    pub fn observe(&mut self, flags: u32) {
        if !self.enabled {
            return;
        }
        if flags & (crate::change::ADD | crate::change::REMOVE | crate::change::SET_MODE) != 0 {
            self.quiet_until = Instant::now() + Duration::from_secs(3);
            self.pending = None;
        } else if flags & crate::change::MOVED != 0 && Instant::now() >= self.quiet_until {
            self.pending = Some(Instant::now());
        }
    }
    pub fn poll(&mut self) -> Result<(), Error> {
        if self
            .pending
            .is_none_or(|at| at.elapsed() < Duration::from_millis(750))
        {
            return Ok(());
        }
        self.checkpoint()
    }
    /// Call before capture/virtual-source teardown. Without an observed movement
    /// notification, a shutdown snapshot must never replace a known profile.
    pub fn checkpoint(&mut self) -> Result<(), Error> {
        let Some(_) = self.pending else {
            return Ok(());
        };
        if Instant::now() < self.quiet_until {
            return Ok(());
        }
        let current = profile(&self.binding)?.0;
        // Changes in topology/geometry get a distinct profile; previous full
        // topology data survives removal of an external display.
        self.store.save(&self.path, current, true)?;
        self.pending = None;
        Ok(())
    }
}
fn check(result: cg::CGError) -> Result<(), Error> {
    if result == cg::CGError::Success {
        Ok(())
    } else {
        Err(Error::Native(format!("CoreGraphics {}", result.0)))
    }
}

/// Read cached USB descriptors only; never open/claim/reset the dock. A missing
/// or duplicate serial prevents persistence rather than guessing a dock.
pub fn dock_identity(registry: u64, connector: u8, edid: &[u8]) -> Result<Identity, Error> {
    let devices = crate::displaylink::usb::devices().map_err(|e| Error::Native(e.to_string()))?;
    let selected = devices
        .iter()
        .find(|d| d.registry_entry_id() == registry)
        .ok_or(Error::Invalid)?;
    let serial = selected
        .serial_number()
        .filter(|s| !s.is_empty())
        .ok_or(Error::Invalid)?;
    if devices
        .iter()
        .filter(|d| {
            d.vendor_id() == selected.vendor_id()
                && d.product_id() == selected.product_id()
                && d.serial_number() == Some(serial)
        })
        .count()
        != 1
    {
        return Err(Error::Invalid);
    }
    Identity::dock(
        edid,
        connector,
        &format!(
            "{:04x}:{:04x}:{serial:?}",
            selected.vendor_id(),
            selected.product_id()
        ),
    )
}
pub fn default_path() -> Result<PathBuf, Error> {
    let home = std::env::var_os("HOME").ok_or(Error::Invalid)?;
    Ok(PathBuf::from(home).join("Library/Application Support/Dock Capture/layouts.v1"))
}
/// Explicit bootstrap command: observe the current user arrangement before the
/// old driver exits. Writes the store only; no CoreGraphics configuration calls.
pub fn save_current(path: &std::path::Path, binding: &Binding) -> Result<(), Error> {
    let (current, _) = profile(binding)?;
    let mut store = Store::load(path)?;
    store.save(path, current, true)?;
    Ok(())
}

/// Project the new source's logical geometry onto the pre-create native
/// topology for lookup only. Restoration still checks fresh runtime facts.
pub fn saved_for_geometry(
    path: &std::path::Path,
    identity: &Identity,
    existing: &[DisplayInfo],
    logical: (u16, u16),
) -> Result<bool, Error> {
    let mut entries = Vec::new();
    let mut uuids = BTreeSet::new();
    for d in existing.iter().filter(|d| d.is_active) {
        let identity = native_identity(d, &mut uuids)?;
        let (x, y, width, height) = coordinates(d)?;
        entries.push(Entry {
            identity,
            x,
            y,
            width,
            height,
        });
    }
    entries.push(Entry {
        identity: identity.clone(),
        x: 0,
        y: 0,
        width: u32::from(logical.0),
        height: u32::from(logical.1),
    });
    Ok(Store::load(path)?.find(&Profile::new(entries)?).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn display(id: u32, uuid: Option<&str>) -> DisplayInfo {
        DisplayInfo {
            id,
            uuid: uuid.map(str::to_owned),
            bounds: crate::Rect::new(0., 0., 1920., 1080.),
            pixel_size: Some((1920, 1080)),
            refresh_hz: Some(60.),
            rotation_degrees: 0.,
            is_main: false,
            is_builtin: false,
            is_active: true,
            is_asleep: false,
            mirrors: None,
            vendor: Some(1),
            model: Some(2),
            serial: Some(0),
            unit: 0,
        }
    }
    fn binding(id: u32) -> Binding {
        Binding {
            id,
            serial: 42,
            identity: Identity::native("physical-edid-identity", None, None, None).unwrap(),
        }
    }
    fn owned(id: u32) -> DisplayInfo {
        let mut d = display(id, Some("volatile-owned-uuid"));
        d.vendor = Some(0x0d0c);
        d.model = Some(1);
        d.serial = Some(42);
        d
    }
    #[test]
    fn runtime_ids_and_owned_uuid_can_change_without_changing_saved_identity() {
        let (first, _) = profile_from(
            &binding(73),
            &[
                display(1, Some("laptop")),
                display(3, Some("acer")),
                owned(73),
            ],
        )
        .unwrap();
        let mut tv = owned(98);
        tv.uuid = Some("changed-owned-uuid".into());
        let (second, _) = profile_from(
            &binding(98),
            &[display(7, Some("laptop")), display(11, Some("acer")), tv],
        )
        .unwrap();
        assert_eq!(first, second);
    }
    #[test]
    fn missing_duplicate_native_identity_and_wrong_owned_identity_fail_closed() {
        assert!(profile_from(&binding(73), &[display(1, None), owned(73)]).is_err());
        let mut duplicate = display(3, Some("same"));
        duplicate.serial = Some(999);
        assert!(profile_from(
            &binding(73),
            &[display(1, Some("same")), duplicate, owned(73)]
        )
        .is_err());
        let mut wrong = owned(73);
        wrong.serial = Some(43);
        assert!(profile_from(&binding(73), &[display(1, Some("laptop")), wrong]).is_err());
        assert!(profile_from(&binding(73), &[display(1, Some("laptop"))]).is_err());
    }
}
