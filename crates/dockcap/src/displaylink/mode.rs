//! Progressive SDR timing validation and Ridge set-mode payloads.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Axis {
    pub active: u16,
    pub blank: u16,
    pub front_porch: u16,
    pub sync_width: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error(
        "{0} timing has zero active/sync dimensions, overflowing totals, or sync outside blanking"
    )]
    Geometry(&'static str),
    #[error("pixel clock or rounded refresh cannot be represented")]
    Clock,
    #[error("Ridge SDR pixel clock exceeds the reconstructed 655.35 MHz limit")]
    RidgeClock,
    #[error("Ridge supports connector indices 0 and 1")]
    Connector,
    #[error("interlaced, stereo, composite-sync or bordered EDID timing is unsupported")]
    DescriptorFlags,
    #[error("DisplayID type-I flags {0:#04x} request interlace/stereo or a reserved aspect ratio")]
    DisplayIdFlags(u8),
}

/// Validated timing. Pixel clock retains its full 32-bit value in 10kHz units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    horizontal: Axis,
    vertical: Axis,
    pixel_clock_10khz: u32,
    horizontal_positive: bool,
    vertical_positive: bool,
    refresh_hz: u16,
}

impl Timing {
    pub fn new(
        pixel_clock_10khz: u32,
        horizontal: Axis,
        vertical: Axis,
        horizontal_positive: bool,
        vertical_positive: bool,
    ) -> Result<Self, Error> {
        for (name, axis) in [("horizontal", horizontal), ("vertical", vertical)] {
            if axis.active == 0
                || axis.sync_width == 0
                || axis.active.checked_add(axis.blank).is_none()
                || u32::from(axis.front_porch) + u32::from(axis.sync_width) > u32::from(axis.blank)
            {
                return Err(Error::Geometry(name));
            }
        }
        let total = u64::from(horizontal.active + horizontal.blank)
            * u64::from(vertical.active + vertical.blank);
        let clock = u64::from(pixel_clock_10khz) * 10000;
        let refresh = (clock + total / 2) / total;
        let refresh_hz = u16::try_from(refresh).map_err(|_| Error::Clock)?;
        if pixel_clock_10khz == 0 || refresh_hz == 0 {
            return Err(Error::Clock);
        }
        Ok(Self {
            horizontal,
            vertical,
            pixel_clock_10khz,
            horizontal_positive,
            vertical_positive,
            refresh_hz,
        })
    }

    pub fn horizontal(&self) -> Axis {
        self.horizontal
    }
    pub fn vertical(&self) -> Axis {
        self.vertical
    }
    pub fn pixel_clock_10khz(&self) -> u32 {
        self.pixel_clock_10khz
    }
    pub fn rounded_refresh_hz(&self) -> u16 {
        self.refresh_hz
    }
    pub fn dimensions(&self) -> (u16, u16) {
        (self.horizontal.active, self.vertical.active)
    }

    /// Exact refresh numerator/denominator, before rounding to the wire's Hz word.
    pub fn refresh_ratio(&self) -> (u64, u64) {
        (
            u64::from(self.pixel_clock_10khz) * 10000,
            u64::from(self.horizontal.active + self.horizontal.blank)
                * u64::from(self.vertical.active + self.vertical.blank),
        )
    }

    /// Decode one EDID 18-byte detailed timing. Descriptor flags are rejected
    /// explicitly instead of inventing polarity or progressive geometry.
    pub fn from_edid_descriptor(d: &[u8; 18]) -> Result<Self, Error> {
        if d[17] & 0x80 != 0
            || d[17] & 0x61 != 0
            || d[17] & 0x18 != 0x18
            || d[15] != 0
            || d[16] != 0
        {
            return Err(Error::DescriptorFlags);
        }
        let horizontal = Axis {
            active: u16::from(d[2]) | (u16::from(d[4] >> 4) << 8),
            blank: u16::from(d[3]) | (u16::from(d[4] & 15) << 8),
            front_porch: u16::from(d[8]) | (u16::from(d[11] >> 6) << 8),
            sync_width: u16::from(d[9]) | (u16::from((d[11] >> 4) & 3) << 8),
        };
        let vertical = Axis {
            active: u16::from(d[5]) | (u16::from(d[7] >> 4) << 8),
            blank: u16::from(d[6]) | (u16::from(d[7] & 15) << 8),
            front_porch: u16::from(d[10] >> 4) | (u16::from((d[11] >> 2) & 3) << 4),
            sync_width: u16::from(d[10] & 15) | (u16::from(d[11] & 3) << 4),
        };
        Self::new(
            u32::from(u16::from_le_bytes([d[0], d[1]])),
            horizontal,
            vertical,
            d[17] & 2 != 0,
            d[17] & 4 != 0,
        )
    }

    /// DisplayID 1.2 type-I timing (20 bytes), not an EDID DTD. The low
    /// nibble of flags is aspect metadata; bit7 means preferred. Neither is a
    /// sync-polarity flag. Units and minus-one fields follow the DisplayID
    /// type-I format, also documented by Linux DRM's DisplayID decoder.
    pub fn from_displayid_type_i(d: &[u8; 20]) -> Result<Self, Error> {
        if d[3] & 0x70 != 0 || d[3] & 0x0f > 8 {
            return Err(Error::DisplayIdFlags(d[3]));
        }
        let word = |offset: usize| u16::from_le_bytes([d[offset], d[offset + 1]]);
        let axis = |offset: usize, name| -> Result<Axis, Error> {
            let plus_one = |value: u16| value.checked_add(1).ok_or(Error::Geometry(name));
            Ok(Axis {
                active: plus_one(word(offset))?,
                blank: plus_one(word(offset + 2))?,
                front_porch: plus_one(word(offset + 4) & 0x7fff)?,
                sync_width: plus_one(word(offset + 6))?,
            })
        };
        let clock = u32::from_le_bytes([d[0], d[1], d[2], 0]) + 1;
        Self::new(
            clock,
            axis(4, "horizontal")?,
            axis(12, "vertical")?,
            d[9] & 0x80 != 0,
            d[17] & 0x80 != 0,
        )
    }

    /// The 80-byte inner48/22 payload; no envelope, encryption or I/O.
    /// Allocation is Ridge's fixed4000/6000 pair, not a width-derived stride.
    pub fn ridge_set_mode_body(
        &self,
        connector: u8,
        counter: u16,
        token: &[u8; 6],
    ) -> Result<[u8; 80], Error> {
        if connector > 1 {
            return Err(Error::Connector);
        }
        if self.pixel_clock_10khz > 65535 {
            return Err(Error::RidgeClock);
        }
        let mut out = [0; 80];
        out[..2].copy_from_slice(&0x48u16.to_le_bytes());
        out[2..4].copy_from_slice(&0x22u16.to_le_bytes());
        out[4..6].copy_from_slice(&counter.to_le_bytes());
        out[22] = connector;
        out[23] = 2; // NM24; the encoder supports8-bit SDR only.
        let h = self.horizontal;
        let v = self.vertical;
        let flags = 0x0400
            | if self.horizontal_positive { 0 } else { 0x0100 }
            | if self.vertical_positive { 0 } else { 0x0200 };
        for (index, word) in [
            h.active,
            h.blank,
            h.front_porch,
            h.sync_width,
            v.active,
            v.blank,
            v.front_porch,
            v.sync_width,
            flags,
            self.refresh_hz,
            0x4000,
            0x6000,
        ]
        .into_iter()
        .enumerate()
        {
            out[26 + index * 2..28 + index * 2].copy_from_slice(&word.to_le_bytes());
        }
        out[58..62].copy_from_slice(&[0x80, 0, 0xff, 0]);
        // Match complete timings, never dimensions alone. Unmatched DTDs have
        // no inferred CTA VIC. Keep the source's sync polarities authoritative.
        let vic = match (self.pixel_clock_10khz, h, v) {
            (
                14850,
                Axis {
                    active: 1920,
                    blank: 280,
                    front_porch: 88,
                    sync_width: 44,
                },
                Axis {
                    active: 1080,
                    blank: 45,
                    front_porch: 4,
                    sync_width: 5,
                },
            ) => 0x2810u16,
            (
                29700,
                Axis {
                    active: 1920,
                    blank: 280,
                    front_porch: 88,
                    sync_width: 44,
                },
                Axis {
                    active: 1080,
                    blank: 45,
                    front_porch: 4,
                    sync_width: 5,
                },
            ) => 0x083f,
            (
                7425,
                Axis {
                    active: 1280,
                    blank: 370,
                    front_porch: 110,
                    sync_width: 40,
                },
                Axis {
                    active: 720,
                    blank: 30,
                    front_porch: 5,
                    sync_width: 5,
                },
            ) => 0x2804,
            _ => 0x0800,
        };
        out[66..68].copy_from_slice(&vic.to_le_bytes());
        out[68..70].copy_from_slice(&0x0200u16.to_le_bytes());
        out[70..74].copy_from_slice(&self.pixel_clock_10khz.to_le_bytes());
        out[74..].copy_from_slice(token);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Common EDID1080p60 detailed timing, not a serialization of our Timing.
    const DTD: [u8; 18] = [
        0x02, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c, 0x45, 0, 0xfd, 0x1e, 0x11, 0,
        0, 0x1e,
    ];

    #[test]
    fn dtd_to_ridge_mode_preserves_exact_clock_geometry_polarity_and_allocation() {
        let timing = Timing::from_edid_descriptor(&DTD).unwrap();
        assert_eq!(timing.dimensions(), (1920, 1080));
        assert_eq!(timing.refresh_ratio(), (148500000, 2475000));
        let body = timing.ridge_set_mode_body(1, 0x1234, &[0x5a; 6]).unwrap();
        assert_eq!(&body[..6], &[0x48, 0, 0x22, 0, 0x34, 0x12]);
        assert_eq!(&body[22..26], &[1, 2, 0, 0]);
        let words: Vec<u16> = body[26..50]
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(
            words,
            [1920, 280, 88, 44, 1080, 45, 4, 5, 0x0400, 60, 0x4000, 0x6000]
        );
        assert_eq!(&body[66..74], &[0x10, 0x28, 0, 2, 2, 0x3a, 0, 0]);
        assert_eq!(&body[74..], &[0x5a; 6]);
    }

    #[test]
    fn negative_sync_polarity_bits_keep_their_axis_assignment() {
        for (flags, expected) in [(0x18, 0x0700u16), (0x1a, 0x0600), (0x1c, 0x0500)] {
            let mut dtd = DTD;
            dtd[17] = flags;
            let body = Timing::from_edid_descriptor(&dtd)
                .unwrap()
                .ridge_set_mode_body(0, 0, &[0; 6])
                .unwrap();
            assert_eq!(
                u16::from_le_bytes(body[42..44].try_into().unwrap()),
                expected
            );
        }
    }

    #[test]
    fn unsupported_flags_invalid_sync_and_large_clock_are_explicit_errors() {
        for flags in [0x9e, 0x7e, 0x1f, 0x16] {
            let mut dtd = DTD;
            dtd[17] = flags;
            assert_eq!(
                Timing::from_edid_descriptor(&dtd),
                Err(Error::DescriptorFlags)
            );
        }
        let original = Timing::from_edid_descriptor(&DTD).unwrap();
        let mut axis = original.horizontal();
        axis.front_porch = 280;
        assert!(matches!(
            Timing::new(14850, axis, original.vertical(), true, true),
            Err(Error::Geometry("horizontal"))
        ));
        let large = Timing::new(
            69949,
            original.horizontal(),
            original.vertical(),
            true,
            true,
        )
        .unwrap();
        assert_eq!(large.pixel_clock_10khz(), 69949);
        assert!(matches!(
            large.ridge_set_mode_body(0, 0, &[0; 6]),
            Err(Error::RidgeClock)
        ));
    }
}
