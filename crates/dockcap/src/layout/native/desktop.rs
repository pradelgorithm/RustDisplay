//! Display actions operate on a fresh snapshot. Only hashes and geometry are persisted.
use super::{check, collect, Binding, Error, Identity, Profile};
use objc2_core_foundation::{CFArray, CFRetained};
use objc2_core_graphics as cg;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalMode {
    pixels: (usize, usize),
    millihertz: u32,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FavoriteLayout {
    pub(super) profile: Profile,
    rates: BTreeMap<Identity, ExternalMode>,
}

impl FavoriteLayout {
    fn validate_switch(&self, target: &Self, owner: &Identity) -> Result<(), Error> {
        let mut projected = self.clone();
        let owned = projected
            .profile
            .entries
            .iter_mut()
            .find(|e| e.identity == *owner)
            .ok_or(Error::Invalid)?;
        let saved = target
            .profile
            .entries
            .iter()
            .find(|e| e.identity == *owner)
            .ok_or(Error::Invalid)?;
        (owned.width, owned.height) = (saved.width, saved.height);
        projected.validate_target(target)
    }

    fn validate_target(&self, target: &Self) -> Result<(), Error> {
        if Profile::new(target.profile.entries.clone())? != target.profile {
            return Err(Error::Invalid);
        }
        if self.profile.key() != target.profile.key()
            || !self.rates.keys().eq(target.rates.keys())
            || self
                .rates
                .iter()
                .any(|(id, mode)| target.rates[id].pixels != mode.pixels)
        {
            return Err(Error::Native(
                "Favorite needs the same displays, resolution and scaling".into(),
            ));
        }
        let screens = &target.profile.entries;
        if screens.iter().filter(|e| (e.x, e.y) == (0, 0)).count() != 1
            || screens
                .iter()
                .any(|e| e.x.unsigned_abs() > 1_000_000 || e.y.unsigned_abs() > 1_000_000)
            || screens.iter().enumerate().any(|(i, a)| {
                screens[..i].iter().any(|b| {
                    i64::from(a.x) < i64::from(b.x) + i64::from(b.width)
                        && i64::from(b.x) < i64::from(a.x) + i64::from(a.width)
                        && i64::from(a.y) < i64::from(b.y) + i64::from(b.height)
                        && i64::from(b.y) < i64::from(a.y) + i64::from(a.height)
                })
            })
        {
            return Err(Error::Invalid);
        }
        // Every screen must share an edge with a screen reachable from the
        // main display. A corrupt favorite must not strand the pointer.
        let mut reachable: Vec<_> = screens.iter().map(|s| (s.x, s.y) == (0, 0)).collect();
        for _ in 1..screens.len() {
            let mut changed = false;
            for (i, a) in screens.iter().enumerate() {
                if !reachable[i]
                    && screens
                        .iter()
                        .enumerate()
                        .any(|(j, b)| reachable[j] && neighbors(a, b))
                {
                    reachable[i] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        if reachable.contains(&false) {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

fn neighbors(a: &crate::layout::Entry, b: &crate::layout::Entry) -> bool {
    let dx = i64::from(a.x) - i64::from(b.x);
    let dy = i64::from(a.y) - i64::from(b.y);
    let horizontal = -i64::from(a.width)..=i64::from(b.width);
    let vertical = -i64::from(a.height)..=i64::from(b.height);
    let edge_x = dx == *horizontal.start() || dx == *horizontal.end();
    let edge_y = dy == *vertical.start() || dy == *vertical.end();
    horizontal.contains(&dx) && vertical.contains(&dy) && edge_x != edge_y
}

pub struct Desktop<'a> {
    binding: Option<&'a Binding>,
    pub(super) layout: FavoriteLayout,
    runtime: Vec<(Identity, u32)>,
}

impl<'a> Desktop<'a> {
    pub fn read(binding: Option<&'a Binding>) -> Result<Self, Error> {
        let displays = crate::display::list_displays().map_err(|e| Error::Native(e.to_string()))?;
        let (profile, runtime) = collect(binding, &displays)?;
        let mut rates = BTreeMap::new();
        for (key, id) in &runtime {
            let d = displays
                .iter()
                .find(|d| d.id == *id)
                .ok_or(Error::Invalid)?;
            if d.is_builtin || binding.is_some_and(|b| b.id == *id) {
                continue;
            }
            if let (Some(pixels), Some(hz)) = (d.pixel_size, d.refresh_hz) {
                rates.insert(
                    key.clone(),
                    ExternalMode {
                        pixels,
                        millihertz: mhz(hz),
                    },
                );
            }
        }
        Ok(Self {
            binding,
            layout: FavoriteLayout { profile, rates },
            runtime,
        })
    }

    pub fn favorite(&self) -> Result<FavoriteLayout, Error> {
        self.validate(&self.layout)?;
        Ok(self.layout.clone())
    }

    pub fn arrange_row(&self, reverse: bool) -> Result<(), Error> {
        let mut target = self.layout.clone();
        target.profile = target.profile.row(reverse)?;
        self.apply(&target)
    }

    pub fn validate(&self, target: &FavoriteLayout) -> Result<(), Error> {
        self.layout.validate_target(target)
    }

    /// Allow a preset change to replace only the owned screen's geometry.
    /// The caller must still validate the complete result after reconnect.
    pub fn validate_mode_switch(&self, target: &FavoriteLayout) -> Result<(), Error> {
        let owner = self.binding.ok_or(Error::Invalid)?;
        self.layout.validate_switch(target, &owner.identity)
    }

    pub fn apply(&self, target: &FavoriteLayout) -> Result<(), Error> {
        if self.layout == *target {
            return Ok(());
        }
        self.validate(target)?;
        let mut plan = Vec::new();
        for entry in &target.profile.entries {
            let id = self
                .runtime
                .iter()
                .find(|(key, _)| key == &entry.identity)
                .ok_or(Error::Invalid)?
                .1;
            let rate = target.rates.get(&entry.identity);
            let mode = match rate {
                Some(want) if self.layout.rates.get(&entry.identity) != rate => {
                    // SAFETY: CoreGraphics specifies CGDisplayMode elements for this array.
                    let modes = unsafe {
                        cg::CGDisplayCopyAllDisplayModes(id, None)
                            .map(|m| CFRetained::cast_unchecked::<CFArray<cg::CGDisplayMode>>(m))
                    }
                    .ok_or(Error::Invalid)?;
                    Some(
                        modes
                            .iter()
                            .find(|mode| {
                                let m = Some(&**mode);
                                cg::CGDisplayMode::is_usable_for_desktop_gui(m)
                                    && cg::CGDisplayMode::width(m) == entry.width as usize
                                    && cg::CGDisplayMode::height(m) == entry.height as usize
                                    && cg::CGDisplayMode::pixel_width(m) == want.pixels.0
                                    && cg::CGDisplayMode::pixel_height(m) == want.pixels.1
                                    && mhz(cg::CGDisplayMode::refresh_rate(m)) == want.millihertz
                            })
                            .ok_or_else(|| {
                                Error::Native(
                                    "Saved refresh rate unavailable at current resolution".into(),
                                )
                            })?,
                    )
                }
                _ => None,
            };
            plan.push((id, entry, mode));
        }
        let fresh = Self::read(self.binding)?;
        if fresh.layout != self.layout || fresh.runtime != self.runtime {
            return Err(Error::Native(
                "Displays changed during setup. Try again".into(),
            ));
        }
        // SAFETY: all IDs revalidated above, modes retained in plan. Cancel on every
        // staging failure. Completion consumes the handle even on failure.
        unsafe {
            let mut config = std::ptr::null_mut();
            check(cg::CGBeginDisplayConfiguration(&mut config))?;
            let staged = (|| {
                for (id, _, mode) in &plan {
                    if let Some(mode) = mode {
                        check(cg::CGConfigureDisplayWithDisplayMode(
                            config,
                            *id,
                            Some(mode),
                            None,
                        ))?;
                    }
                }
                for (id, entry, _) in &plan {
                    check(cg::CGConfigureDisplayOrigin(config, *id, entry.x, entry.y))?;
                }
                Ok::<(), Error>(())
            })();
            if let Err(e) = staged {
                let _ = cg::CGCancelDisplayConfiguration(config);
                return Err(e);
            }
            check(cg::CGCompleteDisplayConfiguration(
                config,
                cg::CGConfigureOption::ForSession,
            ))?;
        }
        if Self::read(self.binding)?.layout != *target {
            return Err(Error::Native(
                "macOS did not retain the requested arrangement or refresh rate".into(),
            ));
        }
        Ok(())
    }
}

fn mhz(hz: f64) -> u32 {
    (hz * 1000.).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Entry;

    fn sample() -> FavoriteLayout {
        let screen = |name, x, y, width| Entry {
            identity: Identity::native(name, None, None, None).unwrap(),
            x,
            y,
            width,
            height: 1080,
        };
        let acer = screen("acer", 1512, -275, 1920);
        let rates = [(
            acer.identity.clone(),
            ExternalMode {
                pixels: (1920, 1080),
                millihertz: 165000,
            },
        )]
        .into_iter()
        .collect();
        FavoriteLayout {
            profile: Profile::new(vec![
                screen("laptop", 0, 0, 1512),
                screen("tv", -2304, -509, 2304),
                acer,
            ])
            .unwrap(),
            rates,
        }
    }

    #[test]
    fn rows_use_logical_widths_and_preserve_main_and_identity() {
        let layout = sample();
        for (reverse, left, right) in [(false, -2304, 1920), (true, -1920, 2304)] {
            let row = layout.profile.row(reverse).unwrap();
            assert_eq!(row.key(), layout.profile.key());
            assert!(row.entries.iter().all(|e| e.y == 0));
            assert!(row.entries.iter().any(|e| e.width == 1512 && e.x == 0));
            assert!(row.entries.iter().any(|e| e.x == left));
            assert!(row.entries.iter().any(|e| e.x == 1512 && e.width == right));
        }
        let mut stacked = layout.profile;
        stacked.entries[0].x = stacked.entries[1].x;
        assert!(stacked.row(true).is_err());
    }

    #[test]
    fn favorite_mode_switch_allows_only_the_owned_screen_to_resize() {
        let original = sample();
        let mut target = original.clone();
        let panel = target.profile.entries.iter_mut().find(|e| e.x < 0).unwrap();
        let owner = panel.identity.clone();
        panel.width = 1920;
        panel.x = -1920;
        assert!(original.validate_target(&target).is_err());
        original.validate_switch(&target, &owner).unwrap();
        target
            .profile
            .entries
            .iter_mut()
            .find(|e| e.x > 0)
            .unwrap()
            .width = 1280;
        assert!(original.validate_switch(&target, &owner).is_err());
    }

    #[test]
    fn favorites_allow_refresh_changes_but_reject_different_screens_scaling_or_overlap() {
        let original = sample();
        let mut target: FavoriteLayout =
            serde_json::from_slice(&serde_json::to_vec(&original).unwrap()).unwrap();
        target.rates.values_mut().next().unwrap().millihertz = 60000;
        original.validate_target(&target).unwrap();
        target.rates.values_mut().next().unwrap().pixels = (3840, 2160);
        assert!(original.validate_target(&target).is_err());
        for change in 0..6 {
            let mut target = original.clone();
            let e = target.profile.entries.iter_mut().find(|e| e.x < 0).unwrap();
            match change {
                0 => e.identity = Identity::native("different", None, None, None).unwrap(),
                1 => e.width = 1920,
                2 => e.x = -5,
                3 => e.x = i32::MIN,
                4 => e.x = -9900,
                _ => target.rates.clear(),
            }
            assert!(original.validate_target(&target).is_err());
        }
    }
}
