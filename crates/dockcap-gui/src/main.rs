//! `dockcap-gui`: a window with connected displays, a live preview, and dock diagnostics.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("dockcap-gui supports macOS only");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
mod app;
#[cfg(target_os = "macos")]
mod names;
#[cfg(target_os = "macos")]
mod worker;

#[cfg(target_os = "macos")]
fn main() -> eframe::Result {
    let mut opts = app::Options {
        demo: false,
        screenshot: None,
        screenshot_after: 5,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--demo" => opts.demo = true,
            "--screenshot" => opts.screenshot = args.next().map(Into::into),
            "--screenshot-after" => {
                opts.screenshot_after = args.next().and_then(|v| v.parse().ok()).unwrap_or(5);
            }
            "--help" | "-h" => {
                println!("usage: dockcap-gui [--demo] [--screenshot FILE.png [--screenshot-after SECONDS]]");
                return Ok(());
            }
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("RustDisplay")
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native(
        "RustDisplay",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc, opts)))),
    )
}
