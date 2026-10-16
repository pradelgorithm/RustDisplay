//! Classification of CoreGraphics display reconfiguration flags.
//!
//! The bit values mirror `CGDisplayChangeSummaryFlags`. On macOS a test asserts they equal
//! the values in the system bindings, so this module stays testable on any host without
//! drifting from the OS definition.

pub const BEGIN_CONFIGURATION: u32 = 1 << 0;
pub const MOVED: u32 = 1 << 1;
pub const SET_MAIN: u32 = 1 << 2;
pub const SET_MODE: u32 = 1 << 3;
pub const ADD: u32 = 1 << 4;
pub const REMOVE: u32 = 1 << 5;
pub const ENABLED: u32 = 1 << 8;
pub const DISABLED: u32 = 1 << 9;
pub const MIRROR: u32 = 1 << 10;
pub const UNMIRROR: u32 = 1 << 11;
pub const DESKTOP_SHAPE_CHANGED: u32 = 1 << 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DisplayChange {
    Added,
    Removed,
    ModeChanged,
    Moved,
    MainChanged,
    Enabled,
    Disabled,
    Mirrored,
    Unmirrored,
    DesktopShapeChanged,
}

/// CoreGraphics calls the callback twice per display per reconfiguration: once with
/// `BEGIN_CONFIGURATION` before the change and once after. The "before" call carries no
/// change information.
pub fn is_begin(flags: u32) -> bool {
    flags & BEGIN_CONFIGURATION != 0
}

/// Changes encoded in `flags`, in a stable order. Empty for a begin-only notification or
/// for flags this crate does not know; unknown bits are ignored, not guessed at.
pub fn classify(flags: u32) -> Vec<DisplayChange> {
    const TABLE: [(u32, DisplayChange); 10] = [
        (ADD, DisplayChange::Added),
        (REMOVE, DisplayChange::Removed),
        (SET_MODE, DisplayChange::ModeChanged),
        (MOVED, DisplayChange::Moved),
        (SET_MAIN, DisplayChange::MainChanged),
        (ENABLED, DisplayChange::Enabled),
        (DISABLED, DisplayChange::Disabled),
        (MIRROR, DisplayChange::Mirrored),
        (UNMIRROR, DisplayChange::Unmirrored),
        (DESKTOP_SHAPE_CHANGED, DisplayChange::DesktopShapeChanged),
    ];
    if is_begin(flags) {
        return Vec::new();
    }
    TABLE
        .iter()
        .filter(|(bit, _)| flags & bit != 0)
        .map(|&(_, c)| c)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_notifications_carry_no_changes() {
        assert!(is_begin(BEGIN_CONFIGURATION | ADD));
        assert!(classify(BEGIN_CONFIGURATION | ADD).is_empty());
    }

    #[test]
    fn combined_flags_are_all_reported_in_stable_order() {
        assert_eq!(
            classify(SET_MODE | ADD | ENABLED),
            vec![
                DisplayChange::Added,
                DisplayChange::ModeChanged,
                DisplayChange::Enabled
            ]
        );
    }

    #[test]
    fn unknown_bits_are_ignored() {
        assert!(classify(1 << 20).is_empty());
        assert_eq!(classify((1 << 20) | REMOVE), vec![DisplayChange::Removed]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn constants_match_the_system_bindings() {
        use objc2_core_graphics::CGDisplayChangeSummaryFlags as F;
        assert_eq!(BEGIN_CONFIGURATION, F::BeginConfigurationFlag.0);
        assert_eq!(MOVED, F::MovedFlag.0);
        assert_eq!(SET_MAIN, F::SetMainFlag.0);
        assert_eq!(SET_MODE, F::SetModeFlag.0);
        assert_eq!(ADD, F::AddFlag.0);
        assert_eq!(REMOVE, F::RemoveFlag.0);
        assert_eq!(ENABLED, F::EnabledFlag.0);
        assert_eq!(DISABLED, F::DisabledFlag.0);
        assert_eq!(MIRROR, F::MirrorFlag.0);
        assert_eq!(UNMIRROR, F::UnMirrorFlag.0);
        assert_eq!(DESKTOP_SHAPE_CHANGED, F::DesktopShapeChangedFlag.0);
    }
}
