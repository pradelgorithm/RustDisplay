//! Human-readable display names from AppKit. Must run on the main thread.

use std::collections::HashMap;

use objc2::runtime::AnyObject;
use objc2::MainThreadMarker;
use objc2_app_kit::NSScreen;
use objc2_foundation::{NSNumber, NSString};

/// Maps CoreGraphics display ids to the names macOS shows in System Settings.
/// Empty when not on the main thread.
pub fn screen_names() -> HashMap<u32, String> {
    let Some(mtm) = MainThreadMarker::new() else {
        return HashMap::new();
    };
    let key = NSString::from_str("NSScreenNumber");
    let mut names = HashMap::new();
    for screen in NSScreen::screens(mtm).iter() {
        let description = screen.deviceDescription();
        let id = description
            .objectForKey(&key)
            .and_then(|v: objc2::rc::Retained<AnyObject>| v.downcast::<NSNumber>().ok())
            .map(|n| n.unsignedIntValue());
        if let Some(id) = id {
            names.insert(id, screen.localizedName().to_string());
        }
    }
    names
}
