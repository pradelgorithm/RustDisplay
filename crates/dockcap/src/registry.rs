//! Reads USB devices and USB-C port state from the IOKit registry (macOS only).
//!
//! Device properties (`USB Product Name`, `idVendor`, ...) are stable keys. USB-C port state
//! comes from a registry class whose name is not public API and differs between hardware
//! generations, so it is read best-effort: if no known class is found the result is `None`
//! ("unknown"), never an empty list that would read as "no ports".

use std::ffi::CString;

use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_io_kit as io;

use crate::diag::{Snapshot, UsbDevice, UsbcPort};
use crate::display::list_displays;

/// Registry classes that have been seen to represent USB-C ports, newest first.
const PORT_CLASSES: [&str; 2] = ["AppleHPMInterfaceType10", "AppleHPMInterfaceType11"];

/// An IOKit object that is released when dropped.
struct Entry(io::io_object_t);

impl Drop for Entry {
    fn drop(&mut self) {
        io::IOObjectRelease(self.0);
    }
}

/// Every registry entry of `class`, or `None` if the lookup itself failed.
fn entries(class: &str) -> Option<Vec<Entry>> {
    let name = CString::new(class).ok()?;
    // SAFETY: `name` is a valid NUL-terminated string for the duration of the call.
    let matching = unsafe { io::IOServiceMatching(name.as_ptr()) }?;
    let mut iterator: io::io_iterator_t = 0;
    // SAFETY: `matching` is consumed by the call; `iterator` is a valid out-pointer.
    // A CFMutableDictionary is a CFDictionary; the cast only widens the static type.
    let matching = unsafe { CFRetained::cast_unchecked::<CFDictionary>(matching) };
    let status = unsafe {
        io::IOServiceGetMatchingServices(io::kIOMainPortDefault, Some(matching), &mut iterator)
    };
    if status != 0 {
        return None;
    }
    let iterator = Entry(iterator);
    let mut found = Vec::new();
    loop {
        let next = io::IOIteratorNext(iterator.0);
        if next == 0 {
            break;
        }
        found.push(Entry(next));
    }
    Some(found)
}

fn property(entry: &Entry, key: &str) -> Option<CFRetained<CFType>> {
    let key = CFString::from_str(key);
    // SAFETY: `entry` is a live registry entry and `key` a valid CFString.
    unsafe { io::IORegistryEntryCreateCFProperty(entry.0, Some(&key), None, 0) }
}

fn string_property(entry: &Entry, key: &str) -> Option<String> {
    property(entry, key)?
        .downcast::<CFString>()
        .ok()
        .map(|s| s.to_string())
}

fn int_property(entry: &Entry, key: &str) -> Option<i64> {
    property(entry, key)?.downcast::<CFNumber>().ok()?.as_i64()
}

fn bool_property(entry: &Entry, key: &str) -> Option<bool> {
    property(entry, key)?
        .downcast::<CFBoolean>()
        .ok()
        .map(|b| b.as_bool())
}

fn strings_property(entry: &Entry, key: &str) -> Vec<String> {
    let Some(array) = property(entry, key).and_then(|v| v.downcast::<CFArray>().ok()) else {
        return Vec::new();
    };
    // Registry arrays of transports hold strings. Elements that are not strings are skipped
    // rather than reinterpreted.
    let array = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(array) };
    (0..array.len())
        .filter_map(|i| {
            // SAFETY: `i` is within `len()`.
            let item = unsafe { array.get_unchecked(i as _) };
            item.downcast_ref::<CFString>().map(|s| s.to_string())
        })
        .collect()
}

pub fn usb_devices() -> Vec<UsbDevice> {
    let Some(devices) = entries("IOUSBHostDevice") else {
        return Vec::new();
    };
    let mut out: Vec<UsbDevice> = devices
        .iter()
        .filter_map(|e| {
            Some(UsbDevice {
                name: string_property(e, "USB Product Name")?,
                vendor_id: u16::try_from(int_property(e, "idVendor")?).ok()?,
                product_id: u16::try_from(int_property(e, "idProduct").unwrap_or(0)).ok()?,
                device_class: u8::try_from(int_property(e, "bDeviceClass").unwrap_or(0)).ok()?,
            })
        })
        .collect();
    out.sort_by(|a, b| {
        (a.vendor_id, a.product_id, &a.name).cmp(&(b.vendor_id, b.product_id, &b.name))
    });
    out
}

/// USB-C ports, or `None` when this hardware's port class is not one we know.
pub fn usbc_ports() -> Option<Vec<UsbcPort>> {
    for class in PORT_CLASSES {
        let Some(found) = entries(class) else {
            continue;
        };
        if found.is_empty() {
            continue;
        }
        let mut ports: Vec<UsbcPort> = found
            .iter()
            .filter_map(|e| {
                Some(UsbcPort {
                    number: u32::try_from(int_property(e, "PortNumber")?).ok()?,
                    connected: bool_property(e, "ConnectionActive").unwrap_or(false),
                    transports_active: strings_property(e, "TransportsActive"),
                    transports_supported: strings_property(e, "TransportsSupported"),
                })
            })
            .collect();
        ports.sort_by_key(|p| p.number);
        return Some(ports);
    }
    None
}

/// Everything [`crate::diag::analyze`] needs, read from the running system.
pub fn snapshot() -> Snapshot {
    Snapshot {
        usb: usb_devices(),
        ports: usbc_ports(),
        displays: list_displays().unwrap_or_default(),
    }
}
