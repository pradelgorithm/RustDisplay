//! Display topology: what is connected, which displays are eligible, and what changed.
//!
//! Platform independent. The macOS layer fills [`DisplayInfo`] from CoreGraphics; everything
//! here is pure so dock edge cases (replug, identical monitors, mirroring) are unit-testable.

use std::collections::HashMap;

use crate::geometry::Rect;
use crate::DisplayId;

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub id: DisplayId,
    /// Display UUID from CoreGraphics. Survives reconnects, unlike `id`; `None` if unavailable.
    pub uuid: Option<String>,
    /// Position and size in the global display coordinate space (points), after rotation.
    pub bounds: Rect,
    /// Pixel size of the current mode in the rotated orientation; `None` when unknown.
    pub pixel_size: Option<(usize, usize)>,
    /// Refresh rate in Hz; `None` when the mode does not specify one (common for LCDs).
    pub refresh_hz: Option<f64>,
    pub rotation_degrees: f64,
    pub is_main: bool,
    pub is_builtin: bool,
    pub is_active: bool,
    pub is_asleep: bool,
    /// The display this one mirrors, if any.
    pub mirrors: Option<DisplayId>,
    pub vendor: Option<u32>,
    pub model: Option<u32>,
    pub serial: Option<u32>,
    /// CoreGraphics unit number; differs between identical monitors on different outputs.
    pub unit: u32,
}

impl DisplayInfo {
    /// An identity that does not depend on `id`. Prefers the OS UUID; otherwise combines
    /// vendor, model, serial and unit. Two displays can still collide (see [`identity_keys`]).
    pub fn identity(&self) -> String {
        if let Some(uuid) = &self.uuid {
            return format!("uuid:{uuid}");
        }
        let n = |v: Option<u32>| v.map_or("?".to_string(), |v| format!("{v:x}"));
        format!(
            "hw:{}:{}:{}:{}",
            n(self.vendor),
            n(self.model),
            n(self.serial),
            self.unit
        )
    }
}

/// One identity per display, in input order. Displays whose identities collide are made unique
/// by a `#n` suffix assigned in ascending `id` order, so the result is deterministic.
pub fn identity_keys(displays: &[DisplayInfo]) -> Vec<String> {
    let mut order: Vec<usize> = (0..displays.len()).collect();
    order.sort_by_key(|&i| displays[i].id);
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut keys = vec![String::new(); displays.len()];
    for i in order {
        let base = displays[i].identity();
        let n = seen.entry(base.clone()).or_insert(0);
        keys[i] = if *n == 0 { base } else { format!("{base}#{n}") };
        *n += 1;
    }
    keys
}

/// Pixel size of a display in its current orientation.
///
/// `mode_pixels` and `mode_points` come from the display mode and describe the unrotated
/// panel; `bounds` is in the rotated global space. The scale factor is taken from the mode and
/// applied to the rotated bounds, so a display rotated by 90 degrees reports swapped sizes.
/// Returns `None` when the mode has no point size or the scale is not uniform.
pub fn derive_pixel_size(
    bounds: &Rect,
    mode_pixels: (usize, usize),
    mode_points: (usize, usize),
) -> Option<(usize, usize)> {
    if mode_pixels.0 == 0 || mode_pixels.1 == 0 || mode_points.0 == 0 || mode_points.1 == 0 {
        return None;
    }
    let sx = mode_pixels.0 as f64 / mode_points.0 as f64;
    let sy = mode_pixels.1 as f64 / mode_points.1 as f64;
    if (sx - sy).abs() > 0.01 * sx.max(sy) || !bounds.is_valid() {
        return None;
    }
    let scale = (sx + sy) / 2.0;
    Some((
        (bounds.width * scale).round() as usize,
        (bounds.height * scale).round() as usize,
    ))
}

/// Which online displays are offered for capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayFilter {
    /// Every active display that is not mirroring another.
    All,
    /// Active, non-mirroring displays other than the built-in panel.
    External,
    /// Exactly these displays, if they are active and not mirroring.
    Ids(Vec<DisplayId>),
}

impl DisplayFilter {
    /// A display must be awake, active and not a mirror of another: capturing a mirror would
    /// duplicate the source display's content.
    pub fn admits(&self, d: &DisplayInfo) -> bool {
        let usable = d.is_active && !d.is_asleep && d.mirrors.is_none();
        usable
            && match self {
                Self::All => true,
                Self::External => !d.is_builtin,
                Self::Ids(ids) => ids.contains(&d.id),
            }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopologyChange {
    Appeared {
        id: DisplayId,
        identity: String,
    },
    Disappeared {
        id: DisplayId,
        identity: String,
    },
    /// The same display (same identity) came back under a different `id`, as after a dock replug.
    IdChanged {
        identity: String,
        old: DisplayId,
        new: DisplayId,
    },
    ModeChanged {
        id: DisplayId,
        old: Option<(usize, usize)>,
        new: Option<(usize, usize)>,
    },
    MirrorChanged {
        id: DisplayId,
        mirrors: Option<DisplayId>,
    },
    FellAsleep(DisplayId),
    WokeUp(DisplayId),
    MainChanged {
        id: DisplayId,
    },
}

/// What changed between two snapshots, in a stable order.
pub fn diff(before: &[DisplayInfo], after: &[DisplayInfo]) -> Vec<TopologyChange> {
    let kb = identity_keys(before);
    let ka = identity_keys(after);
    let old: HashMap<&str, &DisplayInfo> = kb.iter().map(String::as_str).zip(before).collect();
    let new: HashMap<&str, &DisplayInfo> = ka.iter().map(String::as_str).zip(after).collect();

    let mut changes = Vec::new();
    let mut keys: Vec<&str> = old.keys().chain(new.keys()).copied().collect();
    keys.sort_unstable();
    keys.dedup();
    for key in keys {
        match (old.get(key), new.get(key)) {
            (None, Some(n)) => changes.push(TopologyChange::Appeared {
                id: n.id,
                identity: key.into(),
            }),
            (Some(o), None) => changes.push(TopologyChange::Disappeared {
                id: o.id,
                identity: key.into(),
            }),
            (Some(o), Some(n)) => {
                if o.id != n.id {
                    changes.push(TopologyChange::IdChanged {
                        identity: key.into(),
                        old: o.id,
                        new: n.id,
                    });
                }
                if o.pixel_size != n.pixel_size {
                    changes.push(TopologyChange::ModeChanged {
                        id: n.id,
                        old: o.pixel_size,
                        new: n.pixel_size,
                    });
                }
                if o.mirrors != n.mirrors {
                    changes.push(TopologyChange::MirrorChanged {
                        id: n.id,
                        mirrors: n.mirrors,
                    });
                }
                match (o.is_asleep, n.is_asleep) {
                    (false, true) => changes.push(TopologyChange::FellAsleep(n.id)),
                    (true, false) => changes.push(TopologyChange::WokeUp(n.id)),
                    _ => {}
                }
                if !o.is_main && n.is_main {
                    changes.push(TopologyChange::MainChanged { id: n.id });
                }
            }
            (None, None) => {}
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::external;

    fn test_display(id: DisplayId, uuid: Option<&str>) -> DisplayInfo {
        external(id, uuid)
    }

    #[test]
    fn identity_prefers_uuid_and_falls_back_to_hardware_fields() {
        assert_eq!(test_display(5, Some("ABC")).identity(), "uuid:ABC");
        assert_eq!(test_display(5, None).identity(), "hw:1c54:2800:?:5");
    }

    #[test]
    fn identical_monitors_without_uuids_stay_distinct_via_unit_number() {
        let a = test_display(10, None);
        let b = test_display(11, None); // same vendor/model/serial, different unit
        let keys = identity_keys(&[a, b]);
        assert_ne!(keys[0], keys[1]);
    }

    #[test]
    fn fully_colliding_identities_get_deterministic_suffixes() {
        let mut a = test_display(10, None);
        let mut b = test_display(11, None);
        a.unit = 0;
        b.unit = 0;
        // Input order must not change which display gets the suffix.
        let k1 = identity_keys(&[a.clone(), b.clone()]);
        let k2 = identity_keys(&[b, a]);
        assert_eq!(k1[0], k2[1]);
        assert_eq!(k1[1], k2[0]);
        assert!(k1[1].ends_with("#1") && !k1[0].contains('#'));
    }

    #[test]
    fn pixel_size_follows_rotation_through_bounds() {
        let modes = ((3024, 1964), (1512, 982));
        let upright = derive_pixel_size(&Rect::new(0.0, 0.0, 1512.0, 982.0), modes.0, modes.1);
        assert_eq!(upright, Some((3024, 1964)));
        let rotated = derive_pixel_size(&Rect::new(0.0, 0.0, 982.0, 1512.0), modes.0, modes.1);
        assert_eq!(rotated, Some((1964, 3024)));
    }

    #[test]
    fn pixel_size_rejects_unknown_or_non_uniform_scale() {
        let b = Rect::new(0.0, 0.0, 100.0, 100.0);
        assert_eq!(derive_pixel_size(&b, (200, 200), (0, 100)), None);
        assert_eq!(derive_pixel_size(&b, (200, 300), (100, 100)), None);
        assert_eq!(
            derive_pixel_size(&Rect::new(0.0, 0.0, 0.0, 0.0), (200, 200), (100, 100)),
            None
        );
    }

    #[test]
    fn filter_excludes_mirrors_sleepers_inactive_and_builtin() {
        let ext = test_display(2, None);
        let mut mirror = test_display(3, None);
        mirror.mirrors = Some(2);
        let mut asleep = test_display(4, None);
        asleep.is_asleep = true;
        let mut inactive = test_display(5, None);
        inactive.is_active = false;
        let mut builtin = test_display(1, None);
        builtin.is_builtin = true;

        assert!(DisplayFilter::External.admits(&ext));
        for d in [&mirror, &asleep, &inactive, &builtin] {
            assert!(!DisplayFilter::External.admits(d), "{d:?}");
        }
        assert!(DisplayFilter::All.admits(&builtin));
        assert!(!DisplayFilter::All.admits(&mirror));
        assert!(DisplayFilter::Ids(vec![2]).admits(&ext));
        assert!(!DisplayFilter::Ids(vec![9]).admits(&ext));
    }

    #[test]
    fn replug_with_new_ids_is_reported_as_id_change_not_remove_and_add() {
        let before = [test_display(10, Some("U1")), test_display(11, Some("U2"))];
        let after = [test_display(20, Some("U1")), test_display(21, Some("U2"))];
        let changes = diff(&before, &after);
        assert_eq!(
            changes,
            vec![
                TopologyChange::IdChanged {
                    identity: "uuid:U1".into(),
                    old: 10,
                    new: 20
                },
                TopologyChange::IdChanged {
                    identity: "uuid:U2".into(),
                    old: 11,
                    new: 21
                },
            ]
        );
    }

    #[test]
    fn diff_reports_each_kind_of_change() {
        let a = test_display(1, Some("A"));
        let b = test_display(2, Some("B"));
        let mut b2 = b.clone();
        b2.pixel_size = Some((1920, 1080));
        b2.mirrors = Some(1);
        b2.is_asleep = true;
        let c = test_display(3, Some("C"));

        let changes = diff(&[a.clone(), b.clone()], &[b2.clone(), c]);
        assert!(changes.contains(&TopologyChange::Disappeared {
            id: 1,
            identity: "uuid:A".into()
        }));
        assert!(changes.contains(&TopologyChange::Appeared {
            id: 3,
            identity: "uuid:C".into()
        }));
        assert!(changes.contains(&TopologyChange::ModeChanged {
            id: 2,
            old: Some((3840, 2160)),
            new: Some((1920, 1080))
        }));
        assert!(changes.contains(&TopologyChange::MirrorChanged {
            id: 2,
            mirrors: Some(1)
        }));
        assert!(changes.contains(&TopologyChange::FellAsleep(2)));

        let mut woke = b2;
        woke.is_asleep = false;
        assert!(diff(&[b2_asleep(&woke)], &[woke]).contains(&TopologyChange::WokeUp(2)));
        assert!(diff(std::slice::from_ref(&a), std::slice::from_ref(&a)).is_empty());
    }

    fn b2_asleep(d: &DisplayInfo) -> DisplayInfo {
        DisplayInfo {
            is_asleep: true,
            ..d.clone()
        }
    }
}
