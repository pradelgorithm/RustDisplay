//! DisplayLink protocol commands, separate from screen capture.

/// Protocol inspection and explicit USB session experiments. No vendor code is run.
pub fn run(args: &[String]) -> i32 {
    if args
        .first()
        .is_some_and(|action| action == "_owned-source-mode")
    {
        return crate::displaylink_drive::run_mode_helper(&args[1..]);
    }
    use dockcap::displaylink::{control::MetadataQuery, firmware::Firmware, packet::Packet};
    if args
        .first()
        .is_some_and(|action| action == "detail-pattern")
    {
        return crate::displaylink_drive::run_pattern(
            &args[1..],
            crate::displaylink_drive::Pattern::Detail,
        );
    }
    if args.first().is_some_and(|action| action == "red-pattern") {
        return crate::displaylink_drive::run_pattern(
            &args[1..],
            crate::displaylink_drive::Pattern::Red,
        );
    }
    if args.first().is_some_and(|action| action == "pattern") {
        return crate::displaylink_drive::run_pattern(
            &args[1..],
            crate::displaylink_drive::Pattern::Colours,
        );
    }
    if args.first().is_some_and(|action| action == "drive") {
        return crate::displaylink_drive::run(&args[1..]);
    }
    if matches!(args, [action] if action == "usb") {
        return displaylink_usb();
    }
    if let [action, registry] = args {
        if matches!(
            action.as_str(),
            "handshake" | "authenticate" | "control" | "monitors"
        ) {
            return displaylink_handshake(registry, action);
        }
    }
    if let [action, registry, request] = args {
        if action == "query" {
            return displaylink_query(registry, request);
        }
    }
    if matches!(args, [action] if action == "queries") {
        println!("Static reconstruction; USB applicability unverified; no requests sent.");
        for query in MetadataQuery::ALL {
            println!(
                "{} setup={:02x?} timeout_ms={}",
                query.diagnostic_name(),
                query.observed_setup().to_bytes(),
                MetadataQuery::TIMEOUT_MS
            );
        }
        return 0;
    }
    let [action, path] = args else {
        eprintln!("usage: dockcap displaylink firmware PATH.spkg | packet PATH.bin | edid PATH.bin | queries | usb | query REGISTRY_ID fb|fc|fd|fe|family|descriptor22 | handshake REGISTRY_ID | authenticate REGISTRY_ID | control REGISTRY_ID | monitors REGISTRY_ID");
        return 2;
    };
    // ELLA parser's observed maximum; one DL3 packet uses a u16 length.
    let limit = match action.as_str() {
        "firmware" => Firmware::MAX_BYTES as u64,
        "packet" => Packet::MAX_BYTES as u64,
        "edid" => 256 * 128,
        _ => {
            eprintln!("unknown displaylink operation: {action}");
            return 2;
        }
    };
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Read;
        // Bound the read itself, including for nonregular files or files growing after stat.
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(limit + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err("input exceeds protocol length field".into());
        }
        match action.as_str() {
            "firmware" => {
                let firmware = Firmware::parse(&bytes)?;
                println!(
                    "ELLA bytes={} tlv={:?}; payload opaque; authenticity unverified",
                    bytes.len(),
                    firmware.tlv_range()
                );
                for tag in firmware.tags() {
                    print!(
                        "offset={:#x} tag={:#06x} length={}",
                        tag.offset,
                        tag.id,
                        tag.value.len()
                    );
                    if let Ok(text) = tag.text() {
                        print!(" text={text:?}");
                    }
                    println!();
                }
            }
            "edid" => {
                let edid = dockcap::displaylink::edid::Edid::parse(&bytes)?;
                println!("EDID advertised_bytes={} supplied_bytes={} bridge_placeholder={}; offline detailed timing coverage: base, CTA and DisplayID 1.2 type I",
                    edid.bytes().len(),edid.supplied_bytes().len(),edid.is_bridge_placeholder());
                use dockcap::displaylink::preset::Preset;
                for (label, preset) in [
                    ("auto", Preset::Automatic),
                    ("quality", Preset::Quality),
                    ("smooth", Preset::Smooth),
                    ("efficiency", Preset::Efficiency),
                ] {
                    if let Some(plan) = preset.plan(&edid, 0) {
                        let (w, h) = plan.timing.dimensions();
                        let lw = plan.hidpi_width.unwrap_or(w);
                        let lh = u32::from(lw) * u32::from(h) / u32::from(w);
                        println!("preset={label} output={w}x{h}@{}Hz capture_cap={} desktop={lw}x{lh} hidpi={}",plan.timing.rounded_refresh_hz(),plan.fps,plan.hidpi_width.is_some());
                        use dockcap::displaylink::scaling::{DesktopSizes, Scale};
                        let sizes = DesktopSizes::new((w, h), plan.hidpi_width, Scale::Automatic);
                        let choices = Scale::ALL
                            .into_iter()
                            .filter(|scale| *scale != Scale::Automatic)
                            .filter_map(|scale| sizes.choice(scale))
                            .filter(|mode| mode.hi_dpi)
                            .map(|mode| format!("{}x{}", mode.logical.0, mode.logical.1))
                            .collect::<Vec<_>>();
                        println!(
                            "desktop_sizes={label} hidpi=[{}] native={w}x{h}",
                            choices.join(",")
                        );
                    } else {
                        println!("preset={label} unavailable");
                    }
                }
                for entry in edid.detailed_timings() {
                    match entry.result {
                        Ok(timing) => println!("offset={:#x} preferred={} {}x{} clock_10khz={} refresh_hz={} ridge_mode={}",
                            entry.offset,entry.preferred,timing.dimensions().0,timing.dimensions().1,
                            timing.pixel_clock_10khz(),timing.rounded_refresh_hz(),
                            timing.ridge_set_mode_body(0,0,&[0;6]).is_ok()),
                        Err(error) => println!("offset={:#x} timing_issue={error}",entry.offset),
                    }
                }
            }
            "packet" => {
                let packet = Packet::parse(&bytes)?;
                println!("DL3 framing candidate; sync/checksum/command semantics unverified");
                println!("kind={:?} flags={:#04x} block_or_offset={} fragment={:?} ss={:#04x} extension_bytes={} payload_bytes={}", packet.kind(), packet.flags(), packet.block_or_offset_raw(), packet.fragment_raw(), packet.session_sequence_raw(), packet.extension().len(), packet.payload().len());
            }
            _ => unreachable!(),
        }
        Ok(())
    })();
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn displaylink_handshake(registry: &str, phase: &str) -> i32 {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let registry = registry.parse::<u64>()?;
        let device = dockcap::displaylink::usb::devices()?
            .into_iter()
            .find(|d| d.registry_entry_id() == registry)
            .ok_or("selected registry id is not a currently enumerated DisplayLink device")?;
        let mut link = dockcap::displaylink::link::ControlLink::open_ridge(&device)?;
        println!("registry_id={registry}; starting Ridge plaintext preamble; authentication/video not established");
        let response = link.initialize(|stage, result| match result {
            Ok(bytes) => println!("{stage}: bytes={} raw={bytes:02x?}", bytes.len()),
            Err(error) => println!("{stage}: {error}"),
        })?;
        println!("plaintext startup received {} bytes; authentication and display output remain unverified", response.len());
        if phase != "handshake" {
            let session = dockcap::displaylink::session::authenticate(&mut link, |phase| {
                println!("authentication: {phase}")
            })?;
            println!("session possession/locality proofs verified; next_counter={}; encrypted control and display output remain unverified", session.next_counter());
            if phase == "control" || phase == "monitors" {
                let mut control = session.engage(link, |event| println!("control: {event}"))?;
                println!("encrypted control hello verified; counters={:?}; monitor discovery and display output remain unverified", control.counters());
                if phase == "monitors" {
                    let monitors =
                        control.initialize_monitors(|event| println!("monitor setup: {event}"))?;
                    for monitor in &monitors {
                        println!(
                            "connector={} edid_bytes={} raw={:02x?}",
                            monitor.connector,
                            monitor.edid.len(),
                            monitor.edid
                        );
                    }
                    println!(
                        "validated monitor descriptors={}; video output remains unverified",
                        monitors.len()
                    );
                }
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{phase} failed: {error}");
            1
        }
    }
}

fn displaylink_usb() -> i32 {
    match dockcap::displaylink::usb::devices() {
        Ok(devices) => {
            println!("DisplayLink USB inventory; no interfaces claimed or vendor requests sent.");
            for device in devices {
                println!(
                    "registry_id={} bus={} address={} vid={:04x} pid={:04x} product={:?}",
                    device.registry_entry_id(),
                    device.bus_id(),
                    device.device_address(),
                    device.vendor_id(),
                    device.product_id(),
                    device.product_string()
                );
                for interface in device.interfaces() {
                    println!(
                        "  interface={} class={:02x} subclass={:02x} protocol={:02x}",
                        interface.interface_number(),
                        interface.class(),
                        interface.subclass(),
                        interface.protocol()
                    );
                }
                match dockcap::displaylink::usb::layout(&device) {
                    Ok(layout) => {
                        println!("  active_configuration={:?}", layout.active_configuration);
                        for interface in layout.interfaces {
                            println!(
                                "  config={} interface={} alternate={} class={:02x}/{:02x}/{:02x}",
                                interface.configuration,
                                interface.number,
                                interface.alternate,
                                interface.class,
                                interface.subclass,
                                interface.protocol
                            );
                            for endpoint in interface.endpoints {
                                println!("    endpoint={:#04x} attributes={:#04x} max_packet_size_raw={} interval={}", endpoint.address, endpoint.attributes, endpoint.max_packet_size_raw, endpoint.interval);
                            }
                        }
                    }
                    Err(error) => eprintln!("  configuration descriptors unavailable: {error}"),
                }
            }
            0
        }
        Err(error) => {
            eprintln!("USB enumeration failed: {error}");
            1
        }
    }
}

fn displaylink_query(registry: &str, request: &str) -> i32 {
    use dockcap::displaylink::{
        control::MetadataQuery,
        usb::{devices, MetadataConnection},
    };
    let registry = match registry.parse::<u64>() {
        Ok(id) => id,
        Err(_) => {
            eprintln!("registry id must be the decimal id from displaylink usb");
            return 2;
        }
    };
    if request == "family" || request == "descriptor22" {
        use dockcap::displaylink::control::DeviceQuery;
        let query = if request == "family" {
            DeviceQuery::FamilyWord
        } else {
            DeviceQuery::Descriptor22
        };
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let device = devices()?
                .into_iter()
                .find(|d| d.registry_entry_id() == registry)
                .ok_or("selected registry id is not a currently enumerated DisplayLink device")?;
            let bytes = dockcap::displaylink::usb::read_device_query(&device, query)?;
            println!(
                "registry_id={registry} vid={:04x} pid={:04x} setup={:02x?} response={bytes:02x?}",
                device.vendor_id(),
                device.product_id(),
                query.setup().to_bytes()
            );
            if query == DeviceQuery::Descriptor22 {
                let descriptor = dockcap::displaylink::control::NetworkDescriptor::parse(&bytes)?;
                println!(
                    "network_flags={:#010x} endpoint={:?} retry_pending={}",
                    descriptor.flags(),
                    descriptor.endpoint(),
                    descriptor.retry_pending()
                );
            }
            Ok(())
        })();
        return match result {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        };
    }
    let query = match request {
        "fb" => MetadataQuery::CustomerAndBoardId,
        "fc" => MetadataQuery::DeviceType,
        "fd" => MetadataQuery::FirmwareVersion,
        "fe" => MetadataQuery::FirmwareDescriptor,
        _ => {
            eprintln!("request must be fb, fc, fd, fe, family, or descriptor22");
            return 2;
        }
    };
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let device = devices()?
            .into_iter()
            .find(|d| d.registry_entry_id() == registry)
            .ok_or("selected registry id is not a currently enumerated DisplayLink device")?;
        let connection = MetadataConnection::open(&device)?;
        println!(
            "registry_id={registry} vid={:04x} pid={:04x} query={} setup={:02x?}",
            device.vendor_id(),
            device.product_id(),
            query.diagnostic_name(),
            query.observed_setup().to_bytes()
        );
        let response = connection.read(query)?;
        println!("response={response:02x?} (raw; field interpretation unverified)");
        if query == MetadataQuery::FirmwareDescriptor {
            let descriptor = dockcap::displaylink::control::FirmwareDescriptor::parse(&response)?;
            println!(
                "firmware_id={:?} version_bytes={:02x?}",
                std::str::from_utf8(descriptor.firmware_id())?,
                descriptor.version_bytes()
            );
        }
        Ok(())
    })();
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}
