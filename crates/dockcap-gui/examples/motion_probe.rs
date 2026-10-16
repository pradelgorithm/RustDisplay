//! RustDisplay repeatable visual workload for an already-running display.
//! Default is restricted to the owned TV; --benchmark explicitly selects any
//! active identified display for a vendor-independent A/B workload.
//! This changes only its own window, never display modes, mirroring, or arrangement.

#[cfg(target_os = "macos")]
mod probe {
    use std::time::{Duration, Instant};

    use dockcap::display::{display_info, list_displays};
    use eframe::egui::{self, Color32, Mesh, Pos2, Rect, Vec2};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Scene {
        Motion,
        Text,
        Detail,
        Scroll,
    }
    impl Scene {
        fn parse(value: &str) -> Result<Self, Box<dyn std::error::Error>> {
            match value {
                "motion" => Ok(Self::Motion),
                "text" => Ok(Self::Text),
                "detail" => Ok(Self::Detail),
                "scroll" => Ok(Self::Scroll),
                _ => Err("scene must be motion, text, detail or scroll".into()),
            }
        }
        fn moving(self) -> bool {
            matches!(self, Self::Motion | Self::Scroll)
        }
    }
    const HELP: &str = "usage: motion_probe DISPLAY_ID [--seconds 30] [--benchmark --scene motion|text|detail|scroll]\nOnly its own window changes; no display modes or arrangement changes.\n--benchmark explicitly permits a non-dockcap display with a known UUID, for either driver.\nUI callback counts are not physical FPS. Keep window size, occlusion and scaling identical.";

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        let values: Vec<_> = std::env::args_os()
            .skip(1)
            .map(|arg| arg.into_string().map_err(|_| "arguments must be UTF-8"))
            .collect::<Result<_, _>>()?;
        let mut args = values.into_iter();
        let Some(id) = args.next() else {
            return Err(HELP.into());
        };
        if id == "--help" || id == "-h" {
            println!("{HELP}");
            return Ok(());
        }
        let id: u32 = id.parse()?;
        let mut seconds = 30;
        let mut benchmark = false;
        let mut scene = Scene::Motion;
        let mut seen = std::collections::HashSet::new();
        while let Some(flag) = args.next() {
            if !seen.insert(flag.clone()) {
                return Err("duplicate option".into());
            }
            match flag.as_str() {
                "--seconds" => seconds = args.next().ok_or("missing duration")?.parse::<u64>()?,
                "--benchmark" => benchmark = true,
                "--scene" => scene = Scene::parse(&args.next().ok_or("missing scene")?)?,
                _ => return Err(HELP.into()),
            }
        }
        if !(1..=600).contains(&seconds) || (!benchmark && seen.contains("--scene")) {
            return Err("duration must be1..600; --scene requires --benchmark".into());
        }
        let displays = list_displays()?;
        let display = displays
            .iter()
            .find(|d| d.id == id)
            .ok_or("display is not online")?;
        if (!benchmark && (display.vendor != Some(0x0d0c) || display.model != Some(1)))
            || (benchmark && display.uuid.is_none())
            || !display.is_active
            || display.is_asleep
            || display.mirrors.is_some()
            || displays.iter().any(|d| d.mirrors == Some(id))
        {
            return Err("target must be active, awake and unmirrored; default requires dockcap TV, --benchmark requires known UUID".into());
        }
        let b = display.bounds;
        if !b.is_valid()
            || b.width < 400.0
            || b.height < 300.0
            || [b.x, b.y, b.right(), b.bottom()]
                .iter()
                .any(|v| v.abs() > 1_000_000.0)
        {
            return Err("target has unusable window bounds".into());
        }
        println!("motion_probe target_id={id} bounds={b:?} seconds={seconds} benchmark={benchmark} scene={} renderer=wgpu present_mode=AutoVsync; UI paint callbacks are not physical frame or USB delivery counts", match scene {Scene::Motion=>"motion",Scene::Text=>"text",Scene::Detail=>"detail",Scene::Scroll=>"scroll"});
        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title("RustDisplay — Motion Probe")
                .with_position([b.x as f32 + 48.0, b.y as f32 + 72.0])
                .with_inner_size([b.width as f32 - 96.0, b.height as f32 - 144.0])
                .with_clamp_size_to_monitor_size(false),
            renderer: eframe::Renderer::Wgpu,
            wgpu_options: eframe::WgpuConfiguration::default()
                .with_surface_config(eframe::SurfaceConfig::LOW_LATENCY),
            persist_window: false,
            ..Default::default()
        };
        let uuid = display.uuid.clone();
        let vendor = display.vendor;
        let model = display.model;
        eframe::run_native(
            "dockcap-motion-probe",
            options,
            Box::new(move |_| {
                Ok(Box::new(Motion {
                    id,
                    uuid,
                    vendor,
                    model,
                    scene,
                    duration: Duration::from_secs(seconds),
                    started: Some(Instant::now()),
                    checked: Instant::now(),
                    reported: Duration::ZERO,
                    paints: 0,
                    requested_position: Pos2::new(b.x as f32 + 48.0, b.y as f32 + 72.0),
                    requested_size: Vec2::new(b.width as f32 - 96.0, b.height as f32 - 144.0),
                    position_reported: false,
                }))
            }),
        )?;
        Ok(())
    }

    struct Motion {
        id: u32,
        uuid: Option<String>,
        vendor: Option<u32>,
        model: Option<u32>,
        scene: Scene,
        duration: Duration,
        started: Option<Instant>,
        checked: Instant,
        reported: Duration,
        paints: u64,
        requested_position: Pos2,
        requested_size: Vec2,
        position_reported: bool,
    }

    impl Motion {
        fn report(&self, event: &str) {
            let elapsed = self.started.map_or(Duration::ZERO, |start| start.elapsed());
            println!(
                "motion_probe event={event} ui_paint_callbacks={} elapsed_seconds={:.3} ui_callbacks_per_second={:.2} physical_fps=unknown",
                self.paints,
                elapsed.as_secs_f64(),
                self.paints as f64 / elapsed.as_secs_f64().max(0.001),
            );
        }

        fn report_position(&self, event: &str, ctx: &egui::Context, frame: &eframe::Frame) {
            let pixels_per_point = ctx.pixels_per_point();
            let zoom_factor = ctx.zoom_factor();
            ctx.input(|input| {
                let viewport = input.viewport();
                println!("motion_probe position_event={event} requested_outer_position={:?} requested_inner_size={:?} viewport_outer_rect={:?} viewport_inner_rect={:?} native_pixels_per_point={:?} egui_pixels_per_point={} zoom_factor={}",
                    self.requested_position, self.requested_size, viewport.outer_rect,
                    viewport.inner_rect, viewport.native_pixels_per_point,
                    pixels_per_point, zoom_factor);
            });
            if let Some(window) = frame.winit_window() {
                let scale = window.scale_factor();
                println!("motion_probe position_event={event} native_outer_position_physical={:?} native_inner_position_physical={:?} native_outer_size_physical={:?} native_inner_size_physical={:?} native_scale_factor={scale} native_outer_position_logical={:?} native_inner_position_logical={:?} native_current_monitor={:?}",
                    window.outer_position(), window.inner_position(), window.outer_size(),
                    window.inner_size(), window.outer_position().map(|p| p.to_logical::<f64>(scale)),
                    window.inner_position().map(|p| p.to_logical::<f64>(scale)),
                    window.current_monitor().map(|monitor| (monitor.name(), monitor.position(), monitor.size(), monitor.scale_factor())));
            }
        }
    }

    impl Drop for Motion {
        fn drop(&mut self) {
            self.report("closed");
        }
    }

    impl eframe::App for Motion {
        fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            let elapsed = self.started.get_or_insert_with(Instant::now).elapsed();
            if elapsed >= self.duration {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                // Hidden/occluded windows skip `ui`, but eframe still runs `logic`
                // on requested wakeups. Keep the wall-clock deadline alive there.
                ctx.request_repaint_after(
                    (self.duration - elapsed).min(Duration::from_millis(250)),
                );
            }
        }

        fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
            let elapsed = self.started.get_or_insert_with(Instant::now).elapsed();
            let ctx = ui.ctx().clone();
            if elapsed >= self.duration {
                return;
            }
            if self.paints == 0 {
                self.report_position("first_ui", &ctx, frame);
                // Some window systems clamp or defer the initial placement. Apply
                // the requested position after creation, to this window only.
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(
                    self.requested_position,
                ));
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(self.requested_size));
            } else if !self.position_reported && elapsed >= Duration::from_millis(250) {
                self.report_position("after_own_window_placement", &ctx, frame);
                self.position_reported = true;
            }
            // A stale display ID must not turn this into a test on another monitor.
            if self.checked.elapsed() >= Duration::from_secs(1) {
                self.checked = Instant::now();
                let d = display_info(self.id);
                if !d.is_active
                    || d.is_asleep
                    || d.mirrors.is_some()
                    || d.vendor != self.vendor
                    || d.model != self.model
                    || d.uuid != self.uuid
                {
                    eprintln!("motion_probe: target disappeared or changed; closing its window");
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
            }
            self.paints += 1;
            if elapsed.saturating_sub(self.reported) >= Duration::from_secs(5) {
                self.reported = elapsed;
                self.report("progress");
            }
            let rect = ui.max_rect();
            let t = elapsed.as_secs_f32();
            if self.scene == Scene::Motion {
                let color = |phase: f32| {
                    let channel =
                        |offset: f32| ((t * 1.7 + phase + offset).sin() * 110.0 + 127.0) as u8;
                    Color32::from_rgb(channel(0.0), channel(2.1), channel(4.2))
                };
                // Only four colored vertices are uploaded. The GPU interpolates the full
                // changing gradient, avoiding a CPU-sized image or texture per repaint.
                let mut mesh = Mesh::default();
                for (pos, phase) in [
                    (rect.left_top(), 0.0),
                    (rect.right_top(), 1.5),
                    (rect.right_bottom(), 3.0),
                    (rect.left_bottom(), 4.5),
                ] {
                    mesh.colored_vertex(pos, color(phase));
                }
                mesh.add_triangle(0, 1, 2);
                mesh.add_triangle(0, 2, 3);
                ui.painter().add(egui::Shape::mesh(mesh));
                let bar_width = (rect.width() * 0.025).max(8.0);
                let x = rect.left() + (t * 0.4).fract() * (rect.width() - bar_width);
                ui.painter().rect_filled(
                    Rect::from_min_size(
                        Pos2::new(x, rect.top()),
                        Vec2::new(bar_width, rect.height()),
                    ),
                    0.0,
                    Color32::WHITE,
                );
                ui.painter().text(rect.left_top() + Vec2::splat(24.0), egui::Align2::LEFT_TOP,
                format!("GPU motion probe  |  {:.1}s / {}s  |  UI callback {}\nClose this window to stop. Physical FPS is measured separately.", t, self.duration.as_secs(), self.paints),
                egui::FontId::proportional(24.0), Color32::BLACK);
            } else {
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_rgb(243, 245, 247));
                let offset = if self.scene == Scene::Scroll {
                    (t * 100.0) % 36.0
                } else {
                    0.0
                };
                for row in 0..((rect.height() / 36.0) as usize + 2).min(256) {
                    let y = rect.top() + 64.0 + row as f32 * 36.0 - offset;
                    ui.painter().text(
                        Pos2::new(rect.left() + 24.0, y),
                        egui::Align2::LEFT_TOP,
                        "RustDisplay · Aa Bb 0123456789 · Sharp text / fine colour detail",
                        egui::FontId::proportional(if row % 3 == 0 { 16.0 } else { 22.0 }),
                        Color32::from_rgb(16, 24, 32),
                    );
                }
                if self.scene == Scene::Detail {
                    let origin = rect.center();
                    for y in 0..64 {
                        for x in 0..64 {
                            let color = if (x + y) % 2 == 0 {
                                Color32::from_rgb(255, 0, 0)
                            } else {
                                Color32::from_rgb(0, 100, 255)
                            };
                            ui.painter().rect_filled(
                                Rect::from_min_size(
                                    origin + Vec2::new(x as f32 * 2.0, y as f32 * 2.0),
                                    Vec2::splat(2.0),
                                ),
                                0.0,
                                color,
                            );
                        }
                    }
                    for (i, color) in [Color32::RED, Color32::GREEN, Color32::BLUE, Color32::GRAY]
                        .into_iter()
                        .enumerate()
                    {
                        ui.painter().circle_filled(
                            origin + Vec2::new(180.0, i as f32 * 48.0),
                            18.0,
                            color,
                        );
                    }
                }
                ui.painter().text(
                    rect.left_top() + Vec2::splat(24.0),
                    egui::Align2::LEFT_TOP,
                    "RustDisplay independent visual fixture · source rendering, not physical FPS",
                    egui::FontId::proportional(22.0),
                    Color32::from_rgb(16, 24, 32),
                );
            }
            if self.scene.moving() {
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    probe::run()
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("motion_probe supports macOS only");
    std::process::exit(2);
}
