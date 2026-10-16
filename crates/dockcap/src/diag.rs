//! Explains why a connected monitor may not appear, from facts read off the machine.
//!
//! Platform independent: the macOS layer collects a [`Snapshot`]; [`analyze`] turns it into
//! findings. Every finding separates what was *observed* from what is *inferred*, so a wrong
//! inference never masquerades as a measurement.

use crate::topology::DisplayInfo;

/// USB vendor id used by DisplayLink devices.
pub const DISPLAYLINK_VENDOR_ID: u16 = 0x17E9;
/// USB device class of a Billboard device.
pub const USB_CLASS_BILLBOARD: u8 = 0x11;
const DISPLAYPORT: &str = "DisplayPort";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    pub name: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub device_class: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbcPort {
    pub number: u32,
    pub connected: bool,
    pub transports_active: Vec<String>,
    pub transports_supported: Vec<String>,
}

impl UsbcPort {
    fn carries_displayport(&self) -> bool {
        self.transports_active.iter().any(|t| t == DISPLAYPORT)
    }

    fn supports_displayport(&self) -> bool {
        self.transports_supported.iter().any(|t| t == DISPLAYPORT)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub usb: Vec<UsbDevice>,
    /// `None` when port state could not be read, which is different from "no ports".
    pub ports: Option<Vec<UsbcPort>>,
    pub displays: Vec<DisplayInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    pub code: &'static str,
    pub observed: String,
    pub inferred: Option<String>,
    pub suggestion: Option<String>,
}

fn port_list(ports: &[&UsbcPort]) -> String {
    ports
        .iter()
        .map(|p| p.number.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn analyze(s: &Snapshot) -> Vec<Finding> {
    let mut out = Vec::new();
    let ports = s.ports.as_deref();

    let free_dp: Vec<&UsbcPort> = ports
        .map(|ps| {
            ps.iter()
                .filter(|p| !p.connected && p.supports_displayport())
                .collect()
        })
        .unwrap_or_default();
    let displaylink: Vec<&UsbDevice> = s
        .usb
        .iter()
        .filter(|d| d.vendor_id == DISPLAYLINK_VENDOR_ID)
        .collect();

    for d in s
        .usb
        .iter()
        .filter(|d| d.device_class == USB_CLASS_BILLBOARD)
    {
        let suggestion = if free_dp.is_empty() {
            "Use a video output on the dock, or a USB-C port that can carry DisplayPort."
                .to_string()
        } else {
            format!(
                "Plug the adapter into a free USB-C port directly on the Mac (port {}), where it can use DisplayPort Alt Mode, or use a video output on the dock.",
                port_list(&free_dp)
            )
        };
        out.push(Finding {
            severity: Severity::Warning,
            code: "billboard-device",
            observed: format!(
                "USB Billboard device '{}' (vendor {:#06x}) is present.",
                d.name, d.vendor_id
            ),
            inferred: Some(
                "A USB-C video adapter shows up as a Billboard device when it asked for DisplayPort Alt Mode and the port did not provide it, so its monitor will not appear."
                    .to_string(),
            ),
            suggestion: Some(suggestion),
        });
    }

    for d in &displaylink {
        out.push(Finding {
            severity: Severity::Info,
            code: "displaylink-present",
            observed: format!("DisplayLink device '{}' is connected.", d.name),
            inferred: None,
            suggestion: None,
        });
    }

    match ports {
        None => out.push(Finding {
            severity: Severity::Info,
            code: "port-state-unavailable",
            observed: "USB-C port state could not be read on this system.".to_string(),
            inferred: None,
            suggestion: None,
        }),
        Some(ps) => {
            let connected_no_dp: Vec<&UsbcPort> = ps
                .iter()
                .filter(|p| p.connected && !p.carries_displayport())
                .collect();
            if !displaylink.is_empty() && !connected_no_dp.is_empty() {
                let p = connected_no_dp[0];
                out.push(Finding {
                    severity: Severity::Info,
                    code: "no-native-displayport",
                    observed: format!(
                        "Port {} is connected and carries {}, but not DisplayPort.",
                        p.number,
                        p.transports_active.join(", ")
                    ),
                    inferred: Some(
                        "Video through this connection can only come from DisplayLink's driver. A plain DisplayPort Alt Mode adapter on the dock has no video lanes to use."
                            .to_string(),
                    ),
                    suggestion: None,
                });
            }
            if !free_dp.is_empty() {
                out.push(Finding {
                    severity: Severity::Info,
                    code: "free-displayport-ports",
                    observed: format!("Port {} are unused and support DisplayPort.", port_list(&free_dp)),
                    inferred: None,
                    suggestion: Some(
                        "A DisplayPort Alt Mode adapter plugged in there works without DisplayLink."
                            .to_string(),
                    ),
                });
            }
        }
    }

    out.sort_by_key(|f| f.severity != Severity::Warning);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb(name: &str, vendor: u16, class: u8) -> UsbDevice {
        UsbDevice {
            name: name.into(),
            vendor_id: vendor,
            product_id: 0,
            device_class: class,
        }
    }

    fn port(n: u32, connected: bool, active: &[&str]) -> UsbcPort {
        UsbcPort {
            number: n,
            connected,
            transports_active: active.iter().map(|s| s.to_string()).collect(),
            transports_supported: ["CC", "USB2", "USB3", "CIO", "DisplayPort"]
                .map(String::from)
                .to_vec(),
        }
    }

    /// The state read from the user's machine when the HDMI adapter was plugged into the dock.
    fn adapter_behind_dock() -> Snapshot {
        Snapshot {
            usb: vec![
                usb("USB Type-C Digital AV Adapter", 0x343C, USB_CLASS_BILLBOARD),
                usb("Dell Universal Hybrid Video Dock", DISPLAYLINK_VENDOR_ID, 0),
            ],
            ports: Some(vec![
                port(1, true, &["CC", "USB3", "USB2"]),
                port(2, false, &[]),
                port(3, false, &[]),
            ]),
            displays: Vec::new(),
        }
    }

    fn codes(f: &[Finding]) -> Vec<&'static str> {
        f.iter().map(|f| f.code).collect()
    }

    #[test]
    fn adapter_behind_displaylink_dock_is_explained_and_points_at_free_ports() {
        let findings = analyze(&adapter_behind_dock());
        assert_eq!(
            codes(&findings),
            [
                "billboard-device",
                "displaylink-present",
                "no-native-displayport",
                "free-displayport-ports"
            ]
        );
        let b = &findings[0];
        assert_eq!(b.severity, Severity::Warning);
        assert!(
            b.suggestion.as_deref().unwrap().contains("port 2, 3"),
            "{b:?}"
        );
        assert!(b.inferred.is_some(), "an inference must be labelled as one");
        assert!(findings[2].observed.contains("CC, USB3, USB2"));
    }

    #[test]
    fn no_billboard_means_no_warning() {
        let mut s = adapter_behind_dock();
        s.usb.remove(0);
        assert!(analyze(&s).iter().all(|f| f.severity == Severity::Info));
    }

    #[test]
    fn displayport_active_on_the_connected_port_drops_the_no_video_lanes_finding() {
        let mut s = adapter_behind_dock();
        s.ports = Some(vec![
            port(1, true, &["CC", "USB3", "DisplayPort"]),
            port(2, false, &[]),
        ]);
        assert!(!codes(&analyze(&s)).contains(&"no-native-displayport"));
    }

    #[test]
    fn unreadable_ports_are_reported_as_unknown_not_as_empty() {
        let mut s = adapter_behind_dock();
        s.ports = None;
        let findings = analyze(&s);
        assert!(codes(&findings).contains(&"port-state-unavailable"));
        let b = findings
            .iter()
            .find(|f| f.code == "billboard-device")
            .unwrap();
        assert!(
            !b.suggestion.as_deref().unwrap().contains("(port"),
            "must not name ports it cannot see"
        );
        assert!(!codes(&findings).contains(&"free-displayport-ports"));
    }

    #[test]
    fn all_ports_busy_gives_dock_only_advice() {
        let mut s = adapter_behind_dock();
        s.ports = Some(vec![
            port(1, true, &["CC", "USB3", "USB2"]),
            port(2, true, &["CC", "USB2"]),
        ]);
        let b = analyze(&s)
            .into_iter()
            .find(|f| f.code == "billboard-device")
            .unwrap();
        assert!(!b.suggestion.unwrap().contains("(port"));
    }

    #[test]
    fn warnings_sort_before_info() {
        let findings = analyze(&adapter_behind_dock());
        let first_info = findings
            .iter()
            .position(|f| f.severity == Severity::Info)
            .unwrap();
        assert!(findings[..first_info]
            .iter()
            .all(|f| f.severity == Severity::Warning));
    }
}
