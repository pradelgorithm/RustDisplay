use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dockcap::diag::{Finding, Severity};
use dockcap::sink::DisplayStats;
use dockcap::topology::{identity_keys, DisplayInfo};
use dockcap::DisplayId;
use eframe::egui::{self, ColorImage, RichText, TextureHandle, TextureOptions};

use crate::names::screen_names;
use crate::worker::{self, Command, Worker};

pub struct Options {
    pub demo: bool,
    /// Render once to this PNG and exit. Used to check the UI without a human.
    pub screenshot: Option<PathBuf>,
    /// Seconds to wait before taking the screenshot.
    pub screenshot_after: u64,
}

/// What the UI needs from the worker, copied out so no lock is held while drawing.
#[derive(Default)]
struct View {
    displays: Vec<DisplayInfo>,
    active: Vec<DisplayId>,
    given_up: Vec<DisplayId>,
    retained: usize,
    fps: HashMap<DisplayId, f64>,
    stats: HashMap<DisplayId, DisplayStats>,
    findings: Vec<Finding>,
    log: VecDeque<String>,
    capturing: bool,
    all_displays: bool,
    permission_problem: bool,
    demo: bool,
}

pub struct App {
    worker: Worker,
    names: HashMap<u32, String>,
    names_at: Option<Instant>,
    selected: Option<DisplayId>,
    selected_key: Option<String>,
    textures: HashMap<DisplayId, (TextureHandle, u64)>,
    started: Instant,
    screenshot: Option<PathBuf>,
    screenshot_after: Duration,
    screenshot_requested: bool,
    screenshot_done: Arc<AtomicBool>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, opts: Options) -> Self {
        Self {
            worker: worker::spawn(cc.egui_ctx.clone(), opts.demo),
            names: HashMap::new(),
            names_at: None,
            selected: None,
            selected_key: None,
            textures: HashMap::new(),
            started: Instant::now(),
            screenshot: opts.screenshot,
            screenshot_after: Duration::from_secs(opts.screenshot_after),
            screenshot_requested: false,
            screenshot_done: Arc::new(AtomicBool::new(false)),
        }
    }

    fn view(&self) -> View {
        let s = self.worker.shared.lock().unwrap_or_else(|e| e.into_inner());
        View {
            displays: s.displays.clone(),
            active: s.active.clone(),
            given_up: s.given_up.clone(),
            retained: s.retained,
            fps: s.fps.clone(),
            stats: s.stats.clone(),
            findings: s.findings.clone(),
            log: s.log.iter().rev().take(150).rev().cloned().collect(),
            capturing: s.capturing,
            all_displays: s.all_displays,
            permission_problem: s.permission_problem,
            demo: s.demo,
        }
    }

    fn name_of(&self, d: &DisplayInfo) -> String {
        self.names.get(&d.id).cloned().unwrap_or_else(|| {
            if d.is_builtin {
                "Built-in display".into()
            } else {
                format!("Display {}", d.id)
            }
        })
    }

    fn refresh_names(&mut self) {
        if self
            .names_at
            .is_none_or(|t| t.elapsed() > Duration::from_secs(2))
        {
            self.names = screen_names();
            self.names_at = Some(Instant::now());
        }
    }

    fn update_texture(&mut self, ctx: &egui::Context, id: DisplayId) {
        let handle = self
            .worker
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .previews
            .get(&id)
            .cloned();
        let seen = self.textures.get(&id).map(|(_, seq)| *seq);
        let Some(thumb) = handle.and_then(|h| h.take_if_new(seen)) else {
            return;
        };
        let image = ColorImage::from_rgba_unmultiplied([thumb.width, thumb.height], &thumb.rgba);
        match self.textures.get_mut(&id) {
            Some((tex, seq)) => {
                tex.set(image, TextureOptions::LINEAR);
                *seq = thumb.sequence;
            }
            None => {
                let tex = ctx.load_texture(format!("preview-{id}"), image, TextureOptions::LINEAR);
                self.textures.insert(id, (tex, thumb.sequence));
            }
        }
    }

    fn drive_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = self.screenshot.clone() else {
            return;
        };
        if !self.screenshot_requested && self.started.elapsed() > self.screenshot_after {
            self.screenshot_requested = true;
            let done = self.screenshot_done.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                egui::ScreenshotCallback::new(move |image| {
                    if let Err(e) = write_png(&path, &image) {
                        eprintln!("screenshot failed: {e}");
                    }
                    done.store(true, Ordering::SeqCst);
                }),
            ));
        }
        if self.screenshot_done.load(Ordering::SeqCst)
            || self.started.elapsed() > self.screenshot_after + Duration::from_secs(25)
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn send(&self, c: Command) {
        let _ = self.worker.commands.send(c);
    }
}

fn write_png(path: &Path, image: &ColorImage) -> Result<(), Box<dyn std::error::Error>> {
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, image.size[0] as u32, image.size[1] as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
    enc.write_header()?.write_image_data(&bytes)?;
    Ok(())
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.refresh_names();
        self.drive_screenshot(ctx);
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        let view = self.view();
        // The selection follows a monitor's identity, not its display id: after a dock
        // replug the same monitor returns under a new id and should stay selected.
        // While the preferred monitor is away something else is shown, but the preference is
        // kept so the view returns to it when it comes back.
        let keys = identity_keys(&view.displays);
        let preferred = self
            .selected_key
            .as_ref()
            .and_then(|k| keys.iter().position(|x| x == k));
        let fallback = || {
            view.displays
                .iter()
                .position(|d| view.active.contains(&d.id))
                .or((!view.displays.is_empty()).then_some(0))
        };
        let index = preferred.or_else(fallback);
        if self.selected_key.is_none() {
            self.selected_key = index.map(|i| keys[i].clone());
        }
        self.selected = index.map(|i| view.displays[i].id);
        if let Some(id) = self.selected {
            self.update_texture(ctx, id);
        }
        self.textures.retain(|id, _| view.active.contains(id));

        egui::Panel::top("top").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("RustDisplay");
                if view.demo {
                    ui.label(RichText::new("DEMO").color(ui.visuals().warn_fg_color).strong());
                }
                ui.separator();
                let label = if view.capturing { "Stop capture" } else { "Start capture" };
                if ui.button(label).clicked() {
                    self.send(Command::SetCapturing(!view.capturing));
                }
                let mut all = view.all_displays;
                if ui.checkbox(&mut all, "Include built-in display").changed() {
                    self.send(Command::SetAllDisplays(all));
                }
                if ui.button("Rescan diagnostics").clicked() {
                    self.send(Command::RefreshDiagnostics);
                }
                if view.retained > 0 {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        format!("{} session(s) could not be stopped", view.retained),
                    );
                }
            });
            if view.permission_problem {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    "Screen Recording permission is missing. Allow this app in System Settings, Privacy & Security, then press Start capture.",
                );
            }
        });

        egui::Panel::left("displays")
            .default_size(360.0)
            .show(ui, |ui| {
                ui.heading("Displays");
                ui.separator();
                if view.displays.is_empty() {
                    ui.label("No displays reported.");
                }
                for (row, d) in view.displays.iter().enumerate() {
                    let selected = self.selected == Some(d.id);
                    let title = self.name_of(d);
                    if ui
                        .selectable_label(selected, RichText::new(title).strong())
                        .clicked()
                    {
                        self.selected = Some(d.id);
                        self.selected_key = Some(keys[row].clone());
                    }
                    let px = d
                        .pixel_size
                        .map_or("size unknown".into(), |(w, h)| format!("{w} × {h}"));
                    let hz = d
                        .refresh_hz
                        .map_or("rate unspecified".into(), |h| format!("{h:.0} Hz"));
                    let mut tags = vec![if d.is_builtin { "built-in" } else { "external" }];
                    if d.is_main {
                        tags.push("main");
                    }
                    if d.mirrors.is_some() {
                        tags.push("mirror");
                    }
                    if d.is_asleep {
                        tags.push("asleep");
                    }
                    ui.label(RichText::new(format!("{px} px · {hz} · {}", tags.join(", "))).weak());
                    if let Some(uuid) = &d.uuid {
                        ui.label(
                            RichText::new(format!("id {} · {}", d.id, &uuid[..uuid.len().min(8)]))
                                .weak()
                                .small(),
                        );
                    }
                    if view.given_up.contains(&d.id) {
                        ui.colored_label(
                            ui.visuals().error_fg_color,
                            "gave up after repeated failures",
                        );
                    } else if view.active.contains(&d.id) {
                        let fps = view.fps.get(&d.id).copied().unwrap_or(0.0);
                        let cov = view
                            .stats
                            .get(&d.id)
                            .and_then(DisplayStats::mean_dirty_coverage);
                        let cov =
                            cov.map_or(String::new(), |c| format!(" · changed ~{:.1}%", c * 100.0));
                        ui.colored_label(
                            ui.visuals().hyperlink_color,
                            format!("LIVE · {fps:.0} fps{cov}"),
                        );
                    } else {
                        ui.label(
                            RichText::new(if view.capturing {
                                "not captured"
                            } else {
                                "idle"
                            })
                            .weak(),
                        );
                    }
                    ui.add_space(8.0);
                }
            });

        egui::Panel::bottom("bottom")
            .resizable(true)
            .default_size(240.0)
            .min_size(180.0)
            .show(ui, |ui| {
                ui.columns(2, |cols| {
                    cols[0].heading("Why a monitor may not appear");
                    egui::ScrollArea::vertical()
                        .id_salt("findings")
                        .show(&mut cols[0], |ui| {
                            if view.findings.is_empty() {
                                ui.label("Nothing to report.");
                            }
                            for f in &view.findings {
                                let (icon, color) = match f.severity {
                                    Severity::Warning => ("Warning:", ui.visuals().warn_fg_color),
                                    Severity::Info => ("Info:", ui.visuals().weak_text_color()),
                                };
                                ui.colored_label(color, format!("{icon} {}", f.observed));
                                if let Some(i) = &f.inferred {
                                    ui.label(RichText::new(format!("Likely: {i}")).weak());
                                }
                                if let Some(s) = &f.suggestion {
                                    ui.label(format!("Try: {s}"));
                                }
                                ui.add_space(6.0);
                            }
                        });
                    cols[1].heading("Events");
                    egui::ScrollArea::vertical()
                        .id_salt("log")
                        .stick_to_bottom(true)
                        .show(&mut cols[1], |ui| {
                            for line in &view.log {
                                ui.monospace(line);
                            }
                        });
                });
            });

        egui::CentralPanel::default().show(ui, |ui| {
            let Some(id) = self.selected else {
                ui.centered_and_justified(|ui| ui.label("No display selected."));
                return;
            };
            let caption = view.displays.iter().find(|d| d.id == id).map(|d| {
                let px = d
                    .pixel_size
                    .map_or("size unknown".into(), |(w, h)| format!("{w} × {h}"));
                format!("{} · {px}", self.name_of(d))
            });
            if let Some(c) = caption {
                ui.vertical_centered(|ui| ui.label(RichText::new(c).strong()));
            }
            match self.textures.get(&id) {
                Some((tex, _)) => {
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Image::new(tex).shrink_to_fit());
                    });
                }
                None => {
                    ui.centered_and_justified(|ui| {
                        ui.label(if view.capturing {
                            "Waiting for the first frame…"
                        } else {
                            "Press Start capture to see a live preview."
                        });
                    });
                }
            }
        });
    }
}
