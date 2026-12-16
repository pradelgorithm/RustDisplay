//! Virtual desktop geometry is independent of the panel's wire timing.
use crate::layout::Identity;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SIZES_ENV: &str = "RUSTDISPLAY_DESKTOP_SIZES";
pub const SIZES_LIMIT: usize = 8192;
pub type Preferences = BTreeMap<Identity, Scale>;

pub fn parse_preferences(bytes: &[u8]) -> Result<Preferences, String> {
    if bytes.len() > SIZES_LIMIT {
        return Err("Desktop size settings too large".into());
    }
    let map: Preferences = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if map.len() > 64 || !map.keys().all(Identity::valid) {
        return Err("Invalid desktop size settings or too many monitors".into());
    }
    Ok(map)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopMode {
    pub pixels: (u16, u16),
    pub logical: (u16, u16),
    pub hi_dpi: bool,
}
impl DesktopMode {
    pub fn for_output(output: (u16, u16), logical_width: Option<u16>) -> Result<Self, String> {
        if output.0 == 0 || output.1 == 0 {
            return Err("invalid output dimensions".into());
        }
        let Some(width) = logical_width else {
            return Ok(Self {
                pixels: output,
                logical: output,
                hi_dpi: false,
            });
        };
        if width == 0 {
            return Err("invalid source/output dimensions".into());
        }
        let height_product = u32::from(width) * u32::from(output.1);
        if height_product % u32::from(output.0) != 0 {
            return Err(
                "HiDPI width does not preserve the output aspect ratio in whole points".into(),
            );
        }
        let height = u16::try_from(height_product / u32::from(output.0))
            .map_err(|_| "HiDPI logical height exceeds 16 bits")?;
        let pixels = (
            width
                .checked_mul(2)
                .ok_or("HiDPI pixel width exceeds 16 bits")?,
            height
                .checked_mul(2)
                .ok_or("HiDPI pixel height exceeds 16 bits")?,
        );
        if height == 0 || u64::from(pixels.0) * u64::from(pixels.1) * 4 > 128 * 1024 * 1024 {
            return Err("HiDPI backing exceeds the 128 MiB source-frame budget".into());
        }
        Ok(Self {
            pixels,
            logical: (width, height),
            hi_dpi: true,
        })
    }
}

/// Store the short edge so a rotated panel keeps the same point density.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scale {
    #[default]
    Automatic,
    Points900,
    Points1080,
    Points1296,
    Points1440,
    Points1692,
    Native,
}

impl Scale {
    pub const ALL: [Self; 7] = [
        Self::Automatic,
        Self::Points900,
        Self::Points1080,
        Self::Points1296,
        Self::Points1440,
        Self::Points1692,
        Self::Native,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopSizes {
    output: (u16, u16),
    automatic_width: Option<u16>,
    pub requested: Scale,
}

impl DesktopSizes {
    pub fn new(output: (u16, u16), automatic_width: Option<u16>, requested: Scale) -> Self {
        Self {
            output,
            automatic_width,
            requested,
        }
    }

    pub fn choice(self, scale: Scale) -> Option<DesktopMode> {
        let (w, h) = self.output;
        if w == 0 || h == 0 || u64::from(w) * u64::from(h) * 4 > 128 * 1024 * 1024 {
            return None;
        }
        let short: u16 = match scale {
            Scale::Automatic => {
                if self.automatic_width.is_some_and(|width| width > w) {
                    return None;
                }
                return DesktopMode::for_output(self.output, self.automatic_width).ok();
            }
            Scale::Native => return DesktopMode::for_output(self.output, None).ok(),
            Scale::Points900 => 900,
            Scale::Points1080 => 1080,
            Scale::Points1296 => 1296,
            Scale::Points1440 => 1440,
            Scale::Points1692 => 1692,
        };
        // Neither upscale a small source nor offer duplicate native point sizes.
        if short >= w.min(h) || short * 2 < w.min(h) {
            return None;
        }
        let width = (u32::from(short) * u32::from(w) / u32::from(w.min(h))) as u16;
        DesktopMode::for_output(self.output, Some(width)).ok()
    }

    pub fn effective(self) -> Scale {
        if self.choice(self.requested).is_some() {
            self.requested
        } else {
            Scale::Automatic
        }
    }

    pub fn active(self) -> Option<DesktopMode> {
        self.choice(self.effective())
    }

    pub(crate) fn valid(self) -> bool {
        self.choice(Scale::Automatic).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_unbounded_or_unidentified_preferences() {
        assert!(parse_preferences(br#"{"panel":"native"}"#).is_err());
        assert!(parse_preferences(&vec![b' '; SIZES_LIMIT + 1]).is_err());
        let mut map = Preferences::new();
        for n in 0..65 {
            map.insert(
                Identity::native(&n.to_string(), None, None, None).unwrap(),
                Scale::Native,
            );
        }
        assert!(parse_preferences(&serde_json::to_vec(&map).unwrap()).is_err());
        map.pop_first();
        assert_eq!(
            parse_preferences(&serde_json::to_vec(&map).unwrap()).unwrap(),
            map
        );
    }

    #[test]
    fn uhd_and_smooth_preserve_the_requested_workspace() {
        let quality = DesktopSizes::new((3840, 2160), Some(2304), Scale::Points1692);
        let large = quality.active().unwrap();
        assert_eq!(large.logical, (3008, 1692));
        assert_eq!(large.pixels, (6016, 3384));
        assert_eq!(
            quality.choice(Scale::Points1440).unwrap().logical,
            (2560, 1440)
        );
        assert_eq!(
            quality.choice(Scale::Points1080).unwrap().pixels,
            (3840, 2160)
        );
        assert!(quality.choice(Scale::Points900).is_none());
        assert!(!quality.choice(Scale::Native).unwrap().hi_dpi);
        let smooth = DesktopSizes::new((2560, 1440), Some(2304), quality.requested);
        assert_eq!(smooth.effective(), Scale::Automatic);
        assert_eq!(smooth.active().unwrap().logical, (2304, 1296));
        assert_eq!(smooth.requested, Scale::Points1692);
    }

    #[test]
    fn preserve_aspect_and_bound_source_frames() {
        for (output, expected) in [
            ((2160, 3840), (1080, 1920)),
            ((2560, 1600), (1728, 1080)),
            ((3440, 1440), (2580, 1080)),
        ] {
            let sizes = DesktopSizes::new(output, None, Scale::Points1080);
            assert_eq!(sizes.active().unwrap().logical, expected);
        }
        for output in [(1366, 1024), (0, 1440), (10000, 2000), (65535, 65535)] {
            assert!(DesktopSizes::new(output, None, Scale::Automatic)
                .choice(Scale::Points900)
                .is_none());
        }
        let huge = DesktopSizes::new((10000, 2000), None, Scale::Points1440);
        assert!(huge.choice(Scale::Points1440).is_none());
        assert_eq!(huge.effective(), Scale::Automatic);
        assert!(!DesktopSizes::new((3840, 2160), Some(3009), Scale::Native).valid());
    }
}
