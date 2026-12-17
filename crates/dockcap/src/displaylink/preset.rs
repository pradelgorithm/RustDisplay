//! Offline mode selection shared by the menu driver and EDID inspection.
//! Every chosen timing comes from an advertised detailed timing or an explicit CTA video code.
use super::{edid::Edid, mode::Timing};
use std::cmp::Reverse;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Automatic,
    Quality,
    Smooth,
    Efficiency,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub timing: Timing,
    pub fps: u32,
    pub hidpi_width: Option<u16>,
}

impl Preset {
    pub fn plan(self, edid: &Edid<'_>, connector: u8) -> Option<Plan> {
        if edid.is_bridge_placeholder() {
            return None;
        }
        if self == Self::Automatic {
            return Self::automatic(
                Self::Quality.plan(edid, connector),
                Self::Efficiency.plan(edid, connector),
            );
        }
        let timings = edid
            .detailed_timings()
            .into_iter()
            .filter_map(|item| Some((item.preferred, item.result.ok()?)));
        if self == Self::Efficiency {
            // Do not introduce short descriptors into the existing preset
            // ranking or manual offset selection.
            let timing = timings
                .map(|(_, t)| t)
                .find(|t| t.dimensions() == (1920, 1080) && t.rounded_refresh_hz() == 60)
                .or_else(|| edid.cta_1080p60())?;
            timing.ridge_set_mode_body(connector, 0, &[0; 6]).ok()?;
            return Some(Plan {
                timing,
                fps: 60,
                hidpi_width: None,
            });
        }
        self.select(timings, connector)
    }

    // Preserve a known non-16:9 shape even when the monitor accepts TV signals.
    fn automatic(quality: Option<Plan>, efficiency: Option<Plan>) -> Option<Plan> {
        if let Some(native) = quality {
            let (w, h) = native.timing.dimensions();
            if u32::from(w) * 9 != u32::from(h) * 16 {
                return quality;
            }
        }
        efficiency.or(quality)
    }

    fn select(self, timings: impl Iterator<Item = (bool, Timing)>, connector: u8) -> Option<Plan> {
        let candidates: Vec<_> = timings
            .filter(|(_, timing)| {
                let (w, h) = timing.dimensions();
                timing.ridge_set_mode_body(connector, 0, &[0; 6]).is_ok()
                    && u64::from(w) * u64::from(h) * 4 <= 128 * 1024 * 1024
            })
            .collect();
        // Keep the panel's aspect ratio when dropping resolution for smoother
        // motion. Prefer desktop rates to a 24/30 Hz cinema timing.
        let (_, baseline) = candidates.iter().max_by_key(|(preferred, t)| {
            let (w, h) = t.dimensions();
            let hz = t.rounded_refresh_hz();
            (
                hz >= 50,
                *preferred,
                u32::from(w) * u32::from(h),
                Reverse(hz.abs_diff(60)),
            )
        })?;
        let (bw, bh) = baseline.dimensions();
        let timing = candidates
            .iter()
            .filter(|(_, t)| {
                let (w, h) = t.dimensions();
                match self {
                    Self::Quality | Self::Efficiency | Self::Automatic => (w, h) == (bw, bh),
                    Self::Smooth => {
                        u32::from(w) * u32::from(bh) == u32::from(h) * u32::from(bw)
                            && w >= bw.min(1920)
                            && h >= bh.min(1080)
                    }
                }
            })
            .max_by_key(|(preferred, t)| {
                let (w, h) = t.dimensions();
                let hz = t.rounded_refresh_hz();
                let rate = match self {
                    Self::Quality | Self::Efficiency | Self::Automatic => {
                        60 - hz.abs_diff(60).min(60)
                    }
                    Self::Smooth => hz.min(120),
                };
                (
                    hz >= 50,
                    rate,
                    u32::from(w) * u32::from(h),
                    Reverse(hz.abs_diff(60)),
                    *preferred,
                )
            })?
            .1;
        let cap = match self {
            Self::Quality | Self::Efficiency | Self::Automatic => 60,
            Self::Smooth => 120,
        };
        Some(Plan {
            timing,
            fps: u32::from(timing.rounded_refresh_hz()).min(cap),
            hidpi_width: scaled_width((bw, bh), timing.dimensions()),
        })
    }
}

/// Keep the existing 2304×1296 workspace on a 4K panel in either preset.
/// Use the same 3/5 scale for portrait UHD. Other panels default to native
/// points whenever the ratio or the backing-frame budget would be violated.
fn scaled_width((bw, bh): (u16, u16), (w, h): (u16, u16)) -> Option<u16> {
    if bw.min(bh) < 2160 || bw.max(bh) < 3840 {
        return None;
    }
    let width = u32::from(bw) * 3 / 5;
    let height = u32::from(bh) * 3 / 5;
    (width <= u32::from(w)
        && height <= u32::from(h)
        && width * u32::from(h) == height * u32::from(w)
        && u64::from(width) * u64::from(height) * 16 <= 128 * 1024 * 1024)
        .then_some(width as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::displaylink::mode::Axis;
    fn mode(w: u16, h: u16, hz: u16) -> Timing {
        let axis = |active, blank| Axis {
            active,
            blank,
            front_porch: 8,
            sync_width: 8,
        };
        let clock = (u32::from(w + 160) * u32::from(h + 40) * u32::from(hz) + 5000) / 10000;
        Timing::new(clock, axis(w, 160), axis(h, 40), true, true).unwrap()
    }
    #[test]
    fn automatic_prefers_1080p_but_respects_panel_shape_and_mode_availability() {
        let plan = |w, h| {
            Some(Plan {
                timing: mode(w, h, 60),
                fps: 60,
                hidpi_width: None,
            })
        };
        let hd = plan(1920, 1080);
        let uhd = plan(3840, 2160);
        assert_eq!(Preset::automatic(uhd, hd), hd);
        assert_eq!(Preset::automatic(uhd, None), uhd);
        assert_eq!(Preset::automatic(None, hd), hd);
        assert_eq!(Preset::automatic(None, None), None);
        for (w, h) in [(3440, 1440), (1920, 1200), (1080, 1920)] {
            let wide = plan(w, h);
            assert_eq!(Preset::automatic(wide, hd), wide);
        }
    }

    #[test]
    fn ordinary_monitors_keep_native_geometry_and_use_advertised_rates() {
        for (w, h, hz) in [
            (1920, 1080, 75),
            (3440, 1440, 100),
            (1920, 1200, 60),
            (1280, 1024, 60),
            (1080, 1920, 60),
            (2560, 1440, 144),
            (1366, 768, 60),
            (1920, 1080, 30),
        ] {
            let t = mode(w, h, hz);
            for preset in [Preset::Quality, Preset::Smooth] {
                let plan = preset.select([(true, t)].into_iter(), 1).unwrap();
                assert_eq!(plan.timing, t);
                assert_eq!(plan.hidpi_width, None);
                assert!(plan.fps <= u32::from(hz));
            }
        }
    }
    #[test]
    fn uhd_profiles_share_workspace_and_exclude_overclock_and_low_resolution() {
        let timings = [
            (true, mode(3840, 2160, 60)),
            (false, mode(3840, 2160, 120)),
            (false, mode(2560, 1440, 120)),
            (false, mode(1280, 720, 144)),
        ];
        for (preset, index, fps) in [(Preset::Quality, 0, 60), (Preset::Smooth, 2, 120)] {
            let plan = preset.select(timings.into_iter(), 0).unwrap();
            assert_eq!(plan.timing, timings[index].1);
            assert_eq!(plan.fps, fps);
            assert_eq!(plan.hidpi_width, Some(2304));
        }
        assert_eq!(scaled_width((2160, 3840), (2160, 3840)), Some(1296));
        assert_eq!(scaled_width((7680, 4320), (7680, 4320)), None);
    }
    #[test]
    fn no_fabricated_timings_or_stretched_ultrawides() {
        let wide = mode(3440, 1440, 60);
        let choices = [(true, wide), (false, mode(1920, 1080, 120))];
        assert_eq!(
            Preset::Smooth
                .select(choices.into_iter(), 0)
                .unwrap()
                .timing,
            wide
        );
        assert!(Preset::Quality.select(choices.into_iter(), 2).is_none());
        assert!(Preset::Quality
            .select([(true, mode(3840, 2160, 120))].into_iter(), 1)
            .is_none());
        assert!(Preset::Quality.select(std::iter::empty(), 1).is_none());
    }
}
