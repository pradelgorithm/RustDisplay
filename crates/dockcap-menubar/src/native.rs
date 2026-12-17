use crate::Args;
use dockcap::{
    displaylink::scaling::{DesktopSizes, Scale},
    layout::Identity,
};
use dockcap_manager::{DockOutput, Manager, PreferredMode, Slot, State};
use objc2::rc::{autoreleasepool, Retained};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSEventMask, NSMenu, NSMenuItem,
    NSRunningApplication, NSStatusBar, NSStatusItem, NSWorkspace,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSObject, NSObjectProtocol, NSString, NSURL};
use std::time::{Duration, Instant};
use std::{
    cell::Cell,
    panic::{catch_unwind, AssertUnwindSafe},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Start,
    Access,
    Stop,
    Retry,
    Mode(PreferredMode),
    Size(Scale),
    Output(DockOutput),
    Logs,
    Arrange,
    Row(bool),
    Save(Slot),
    Restore(Slot),
}
#[derive(Default)]
struct Actions {
    pending: Cell<Option<Action>>,
    quitting: Cell<bool>,
    panicked: Cell<bool>,
}
impl Actions {
    fn choose(&self, tag: isize) {
        if tag == 7 {
            self.quitting.set(true);
            self.pending.set(None);
            return;
        }
        if self.quitting.get() && tag != 3 && tag != 6 {
            return;
        }
        let action = match tag {
            1 => Some(Action::Start),
            2 => Some(Action::Stop),
            3 => Some(Action::Retry),
            4 => Some(Action::Mode(PreferredMode::Quality)),
            5 => Some(Action::Mode(PreferredMode::Smooth)),
            6 => Some(Action::Logs),
            8 => Some(Action::Arrange),
            9 => Some(Action::Row(false)),
            10 => Some(Action::Row(true)),
            11 => Some(Action::Save(Slot::A)),
            12 => Some(Action::Restore(Slot::A)),
            13 => Some(Action::Save(Slot::B)),
            14 => Some(Action::Restore(Slot::B)),
            15 => Some(Action::Access),
            16 => Some(Action::Output(DockOutput::Auto)),
            17 => Some(Action::Output(DockOutput::Zero)),
            18 => Some(Action::Output(DockOutput::One)),
            19 => Some(Action::Mode(PreferredMode::Efficiency)),
            30 => Some(Action::Mode(PreferredMode::Automatic)),
            20.. => Scale::ALL
                .get((tag - 20) as usize)
                .copied()
                .map(Action::Size),
            _ => None,
        };
        // One pending intent is bounded. Quit is a separate sticky latch.
        self.pending.set(action);
    }
}
define_class!(
    // SAFETY: NSObject has no subclassing invariants. Actions only mutate Cells
    // on the main thread; no manager/resource owners live behind ObjC callbacks.
    #[unsafe(super(NSObject))]
    #[thread_kind=MainThreadOnly]
    #[ivars=Actions]
    struct DockCaptureMenuTarget;
    unsafe impl NSObjectProtocol for DockCaptureMenuTarget {}
    impl DockCaptureMenuTarget {
        #[unsafe(method(choose:))]
        fn choose(&self,sender:&NSMenuItem) {
            if catch_unwind(AssertUnwindSafe(|| {
                self.ivars().choose(sender.tag());
            })).is_err() {self.ivars().panicked.set(true);self.ivars().quitting.set(true);}
        }
    }
);
impl DockCaptureMenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Actions::default());
        // SAFETY: NSObject init and the retained init family match this class.
        unsafe { msg_send![super(this), init] }
    }
}
#[derive(PartialEq, Eq)]
struct MenuView {
    label: &'static str,
    detail: String,
    start: bool,
    needs_access: bool,
    vendor_active: bool,
    stop: bool,
    retry: bool,
    retry_label: &'static str,
    quitting: bool,
    mode: PreferredMode,
    output: DockOutput,
    desktop: Option<(Identity, DesktopSizes)>,
    layout_enabled: bool,
    favorites: [bool; 2],
}
struct MenuBar {
    // Remember the last explicit preflight, even when a layout action
    // replaces the detail line. Never poll the privacy service on idle ticks.
    needs_access: bool,
    mtm: MainThreadMarker,
    bar: Retained<NSStatusBar>,
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    target: Retained<DockCaptureMenuTarget>,
    state: Retained<NSMenuItem>,
    detail: Retained<NSMenuItem>,
    start: Retained<NSMenuItem>,
    access: Retained<NSMenuItem>,
    stop: Retained<NSMenuItem>,
    retry: Retained<NSMenuItem>,
    automatic: Retained<NSMenuItem>,
    quality: Retained<NSMenuItem>,
    outputs: [Retained<NSMenuItem>; 3],
    size: Retained<NSMenuItem>,
    sizes: Vec<Retained<NSMenuItem>>,
    smooth: Retained<NSMenuItem>,
    efficiency: Retained<NSMenuItem>,
    actions: Vec<Retained<NSMenuItem>>,
    layout: Vec<Retained<NSMenuItem>>,
    favorites: [(Retained<NSMenuItem>, Retained<NSMenuItem>); 2],
    last_view: Option<MenuView>,
}
fn size_label(sizes: DesktopSizes, scale: Scale) -> Option<String> {
    let (w, h) = sizes.choice(scale)?.logical;
    Some(match scale {
        Scale::Automatic if sizes.requested != sizes.effective() => {
            format!("Automatic · {w} × {h} (temporary)")
        }
        Scale::Automatic => format!("Automatic · {w} × {h}"),
        Scale::Native => format!("{w} × {h} · Native"),
        _ => format!("{w} × {h} · HiDPI"),
    })
}

impl MenuBar {
    fn new(mtm: MainThreadMarker) -> Result<Self> {
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(-1.0);
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("RustDisplay"));
        menu.setAutoenablesItems(false);
        let target = DockCaptureMenuTarget::new(mtm);
        let make_in = |parent: &NSMenu, title: &str, tag: Option<isize>| {
            // SAFETY: all action selectors name choose: with the exact one-object
            // sender ABI; this owner's retained target outlives attached items.
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    tag.map(|_| sel!(choose:)),
                    &NSString::from_str(""),
                )
            };
            if let Some(tag) = tag {
                item.setTag(tag);
                unsafe {
                    item.setTarget(Some(&target));
                }
            } else {
                item.setEnabled(false);
            }
            parent.addItem(&item);
            item
        };
        let make = |title: &str, tag| make_in(&menu, title, tag);
        let state = make("RustDisplay", None);
        let detail = make("Initializing controller…", None);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let access = make("Screen Recording Access…", Some(15));
        let start = make("Start", Some(1));
        let stop = make("Stop", Some(2));
        let retry = make("Retry Connection", Some(3));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let automatic = make("Automatic · Prefer 1080p60", Some(30));
        let quality = make("Quality · Prefer resolution", Some(4));
        let smooth = make("Smooth · Prefer refresh rate", Some(5));
        let efficiency = make("Efficiency · 1080p at 60 Hz", Some(19));
        let size = make("Desktop Size", None);
        let submenu =
            NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Desktop Size"));
        submenu.setAutoenablesItems(false);
        size.setSubmenu(Some(&submenu));
        let sizes: Vec<_> = (0..Scale::ALL.len())
            .map(|index| make_in(&submenu, "", Some(20 + index as isize)))
            .collect();
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let outputs = [
            make("Dock Output · Automatic", Some(16)),
            make("Dock Output 0", Some(17)),
            make("Dock Output 1", Some(18)),
        ];
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let arrange = make("Arrange Displays…", Some(8));
        let layout = vec![
            make("Align in a Row", Some(9)),
            make("Reverse Display Order", Some(10)),
        ];
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let favorites = [
            (
                make("Apply Favorite A", Some(12)),
                make("Save Favorite A", Some(11)),
            ),
            (
                make("Apply Favorite B", Some(14)),
                make("Save Favorite B", Some(13)),
            ),
        ];
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let logs = make("Open Logs", Some(6));
        let quit = make("Quit RustDisplay", Some(7));
        let mut actions = vec![
            start.clone(),
            access.clone(),
            stop.clone(),
            retry.clone(),
            automatic.clone(),
            quality.clone(),
            smooth.clone(),
            efficiency.clone(),
            arrange,
            logs,
            quit,
        ];
        actions.extend(outputs.iter().cloned());
        actions.extend(sizes.iter().cloned());
        actions.extend(layout.iter().cloned());
        for (restore, save) in &favorites {
            actions.extend([restore.clone(), save.clone()]);
        }
        if let Some(button) = item.button(mtm) {
            button.setTitle(&NSString::from_str("RD"));
            button.setToolTip(Some(&NSString::from_str("RustDisplay")));
        } else {
            bar.removeStatusItem(&item);
            return Err("status bar button unavailable".into());
        }
        item.setMenu(Some(&menu));
        Ok(Self {
            needs_access: false,
            mtm,
            bar,
            item,
            menu,
            target,
            state,
            detail,
            start,
            access,
            stop,
            retry,
            automatic,
            quality,
            outputs,
            size,
            sizes,
            smooth,
            efficiency,
            actions,
            layout,
            favorites,
            last_view: None,
        })
    }
    fn update(
        &mut self,
        manager: &Manager,
        error: Option<&str>,
        quitting: bool,
        retry_cleanup: bool,
        favorites: [bool; 2],
        vendor_active: bool,
    ) {
        let snapshot = manager.snapshot();
        let needs_access =
            show_access_warning(self.needs_access, quitting, vendor_active, &snapshot.state);
        let label = if retry_cleanup {
            "Quit cleanup needs attention"
        } else if quitting {
            "Stopping before quitting…"
        } else {
            match snapshot.state {
                State::Stopped if vendor_active => "DisplayLink Manager is open",
                State::Stopped if needs_access => "Screen Recording required for this build",
                State::Stopped => "RustDisplay driver stopped",
                State::Discovering => "Looking for dock…",
                State::WaitingForDock => "Waiting for dock",
                State::Starting => "Starting display…",
                State::Running => "USB ready",
                State::Stopping => "Stopping display…",
                State::Backoff => "Connection retry pending",
                State::Refused => "Connection needs attention",
            }
        };
        let view = MenuView {
            label,
            needs_access,
            detail: short_message(match snapshot.state {
                State::Backoff | State::Refused if !snapshot.message.is_empty() => {
                    &snapshot.message
                }
                State::Stopped | State::WaitingForDock | State::Discovering => {
                    error.unwrap_or("Arrangement and favorites available")
                }
                _ => error.unwrap_or(&snapshot.message),
            }),
            start: !quitting && !snapshot.enabled && !vendor_active,
            vendor_active,
            stop: !quitting && (snapshot.enabled || snapshot.child_id.is_some()),
            retry: retry_cleanup || (!quitting && snapshot.enabled),
            retry_label: if retry_cleanup {
                "Retry Quit Cleanup"
            } else if snapshot.child_id.is_some() {
                "Reconnect Display"
            } else {
                "Retry Connection"
            },
            quitting,
            mode: snapshot.mode,
            output: snapshot.output,
            desktop: snapshot.desktop,
            layout_enabled: !quitting
                && matches!(
                    snapshot.state,
                    State::Running | State::Stopped | State::WaitingForDock | State::Discovering
                ),
            favorites,
        };
        // Compare rendered facts, not PID/log-path noise. Idle ticks create no
        // Foundation strings and do not mutate native menu controls.
        if self.last_view.as_ref() == Some(&view) {
            return;
        }
        if let Some(button) = self.item.button(self.mtm) {
            button.setTitle(&NSString::from_str(if view.needs_access {
                "RD!"
            } else {
                "RD"
            }));
            button.setToolTip(Some(&NSString::from_str(if view.needs_access {
                "RustDisplay needs Screen Recording access. Open the RD! menu."
            } else {
                "RustDisplay"
            })));
        }
        self.state.setTitle(&NSString::from_str(view.label));
        self.detail.setTitle(&NSString::from_str(&view.detail));
        self.start
            .setTitle(&NSString::from_str(if view.vendor_active {
                "Quit DisplayLink Manager to Start"
            } else {
                "Start"
            }));
        self.start.setEnabled(view.start);
        self.access.setEnabled(view.start);
        self.stop.setEnabled(view.stop);
        self.retry.setTitle(&NSString::from_str(view.retry_label));
        self.retry.setEnabled(view.retry);
        for (item, output) in
            self.outputs
                .iter()
                .zip([DockOutput::Auto, DockOutput::Zero, DockOutput::One])
        {
            item.setEnabled(!quitting);
            item.setState(if snapshot.output == output { 1 } else { 0 });
        }
        let desktop = view.desktop.as_ref().map(|(_, sizes)| *sizes);
        let title = desktop.and_then(DesktopSizes::active).map_or_else(
            || "Desktop Size".to_string(),
            |mode| format!("Desktop Size · {} × {}", mode.logical.0, mode.logical.1),
        );
        self.size.setTitle(&NSString::from_str(&title));
        self.size.setEnabled(
            !quitting
                && desktop.is_some()
                && snapshot.mode != PreferredMode::Efficiency
                && !(snapshot.mode == PreferredMode::Automatic
                    && desktop.is_some_and(|sizes| {
                        sizes
                            .choice(Scale::Native)
                            .is_some_and(|mode| mode.pixels == (1920, 1080))
                    })),
        );
        for (item, scale) in self.sizes.iter().zip(Scale::ALL) {
            let label = desktop.and_then(|sizes| size_label(sizes, scale));
            item.setHidden(label.is_none());
            item.setEnabled(!quitting && label.is_some());
            if let Some(title) = label {
                item.setTitle(&NSString::from_str(&title));
            }
            item.setState(if desktop.is_some_and(|sizes| sizes.effective() == scale) {
                1
            } else {
                0
            });
        }
        self.automatic.setEnabled(!quitting);
        self.automatic
            .setState(if snapshot.mode == PreferredMode::Automatic {
                1
            } else {
                0
            });
        self.quality.setEnabled(!quitting);
        self.smooth.setEnabled(!quitting);
        self.efficiency.setEnabled(!quitting);
        self.efficiency
            .setState(if snapshot.mode == PreferredMode::Efficiency {
                1
            } else {
                0
            });
        self.quality
            .setState(if snapshot.mode == PreferredMode::Quality {
                1
            } else {
                0
            });
        self.smooth
            .setState(if snapshot.mode == PreferredMode::Smooth {
                1
            } else {
                0
            });
        for item in &self.layout {
            item.setEnabled(view.layout_enabled);
        }
        for ((restore, save), (slot, exists)) in self
            .favorites
            .iter()
            .zip(["A", "B"].into_iter().zip(view.favorites))
        {
            restore.setEnabled(view.layout_enabled && exists);
            save.setEnabled(view.layout_enabled);
            let verb = if exists { "Replace" } else { "Save" };
            save.setTitle(&NSString::from_str(&format!("{verb} Favorite {slot}")));
        }
        self.last_view = Some(view);
    }
}
impl Drop for MenuBar {
    fn drop(&mut self) {
        // Disconnect weak targets/actions before releasing retained owners. No
        // timer or observer is installed; the Rust event loop owns all ticks.
        for item in &self.actions {
            unsafe {
                item.setTarget(None);
                item.setAction(None);
            }
        }
        self.item.setMenu(None);
        self.bar.removeStatusItem(&self.item);
        self.menu.removeAllItems();
    }
}
fn short_message(message: &str) -> String {
    message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(160)
        .collect()
}
fn open_displays() -> Result<()> {
    let url = NSURL::URLWithString(&NSString::from_str(
        "x-apple.systempreferences:com.apple.Displays-Settings.extension",
    ))
    .ok_or("Invalid Displays settings URL")?;
    if !NSWorkspace::sharedWorkspace().openURL(&url) {
        return Err("Open System Settings → Displays to arrange your displays".into());
    }
    Ok(())
}
fn open_logs(manager: &Manager) -> Result<()> {
    let path = manager
        .log_path()
        .to_str()
        .ok_or("log path is not valid UTF-8")?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    if !NSWorkspace::sharedWorkspace().openURL(&url) {
        return Err("macOS could not open the log file".into());
    }
    Ok(())
}
// Apple does not document this anchor; if it stops resolving, System Settings
// still opens, only not on the Screen Recording list.
const SCREEN_RECORDING_PANE: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
fn vendor_running() -> bool {
    NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(
        "com.displaylink.DisplayLinkUserAgent",
    ))
    .iter()
    .any(|app| !app.isTerminated())
}

#[derive(Debug, PartialEq, Eq)]
enum StartDecision {
    VendorBusy,
    NeedsAccess,
    Start,
}

fn show_access_warning(denied: bool, quitting: bool, vendor_active: bool, state: &State) -> bool {
    denied && !quitting && !vendor_active && *state == State::Stopped
}

fn start_decision(vendor_active: bool, preflight: impl FnOnce() -> bool) -> StartDecision {
    if vendor_active {
        StartDecision::VendorBusy
    } else if preflight() {
        StartDecision::Start
    } else {
        StartDecision::NeedsAccess
    }
}

// Only an explicit Access action may request permission or open Settings.
// Launch, Start and retries never navigate away from the menu.
fn request_access(needs_access: &mut bool) -> Result<()> {
    if vendor_running() {
        return Err("Quit DisplayLink Manager first".into());
    }
    *needs_access = !(dockcap::capture::has_screen_recording_access()
        || dockcap::capture::request_screen_recording_access());
    if !*needs_access {
        return Ok(());
    }
    let url = NSURL::URLWithString(&NSString::from_str(SCREEN_RECORDING_PANE))
        .ok_or("Invalid Screen Recording settings URL")?;
    if !NSWorkspace::sharedWorkspace().openURL(&url) {
        return Err("Open Screen Recording in Privacy & Security".into());
    }
    Err("Already enabled? Remove the old entry, add this app again, then reopen it.".into())
}
fn start_capture(manager: &mut Manager, needs_access: &mut bool) -> Result<()> {
    let decision = start_decision(
        vendor_running(),
        dockcap::capture::has_screen_recording_access,
    );
    *needs_access = decision == StartDecision::NeedsAccess;
    match decision {
        StartDecision::VendorBusy => Ok(()),
        StartDecision::NeedsAccess => Err(
            "Choose Screen Recording Access… An older approval may still show as enabled.".into(),
        ),
        StartDecision::Start => {
            manager.start();
            Ok(())
        }
    }
}

pub(super) fn run(args: Args) -> Result<()> {
    let mtm = MainThreadMarker::new().ok_or("menu bar must run on the main thread")?;
    // Manager owns the single-instance guard before log/state files are opened.
    let mut manager = Manager::new(args.driver, args.data_dir)?;
    // Startup also needs a pool: CLI-launched AppKit has no NSApplicationMain
    // pool supplying ownership for framework-created autoreleased objects.
    let (app, mut ui) = autoreleasepool(|_| -> Result<_> {
        let app = NSApplication::sharedApplication(mtm);
        // A bundled LSUIElement application may already be accessory-only.
        // Observe the desired state before interpreting a no-change result.
        if app.activationPolicy() != NSApplicationActivationPolicy::Accessory
            && !app.setActivationPolicy(NSApplicationActivationPolicy::Accessory)
            && app.activationPolicy() != NSApplicationActivationPolicy::Accessory
        {
            return Err(format!(
                "could not select accessory application mode: {:?}",
                app.activationPolicy()
            )
            .into());
        }
        let ui = MenuBar::new(mtm)?;
        app.finishLaunching();
        Ok((app, ui))
    })?;
    let mut error = autoreleasepool(|_| {
        if args.paused {
            None
        } else {
            start_capture(&mut manager, &mut ui.needs_access)
                .err()
                .map(|e| short_message(&e.to_string()))
        }
    });
    let mut vendor_active = autoreleasepool(|_| vendor_running());
    let mut vendor_checked = Instant::now();
    let mut favorite_slots = [Slot::A, Slot::B].map(|slot| manager.has_favorite(slot));
    let mut pending = None;
    let mut quitting = false;
    let mut retry_cleanup = false;
    loop {
        let done = autoreleasepool(|_| {
            if ui.target.ivars().quitting.get() && !quitting {
                quitting = true;
                pending = None;
                if let Err(problem) = manager.stop() {
                    error = Some(short_message(&problem.to_string()));
                }
            }
            if let Some(action) = ui.target.ivars().pending.take() {
                if !matches!(action, Action::Logs) {
                    pending = None;
                }
                let mut notice = None;
                let result: Result<()> = match action {
                    Action::Start => start_capture(&mut manager, &mut ui.needs_access),
                    Action::Access => request_access(&mut ui.needs_access).map(|()| {
                        notice = Some("Screen Recording access confirmed. Choose Start.".into());
                    }),
                    Action::Stop => manager.stop().map_err(Into::into),
                    Action::Retry => {
                        if quitting {
                            retry_cleanup = false;
                            manager.stop().map_err(Into::into)
                        } else {
                            manager.retry().map_err(Into::into)
                        }
                    }
                    Action::Mode(mode) => manager.select_mode(mode).map_err(Into::into),
                    Action::Size(scale) => {
                        match ui.last_view.as_ref().and_then(|v| v.desktop.as_ref()) {
                            Some((id, _)) => manager.select_scale(id, scale).map_err(Into::into),
                            None => Err("Wait for a dock display to connect".into()),
                        }
                    }
                    Action::Output(output) => manager.select_output(output).map_err(Into::into),
                    Action::Arrange => open_displays(),
                    Action::Row(reverse) => manager
                        .arrange_row(reverse)
                        .map(|()| {
                            notice = Some("Displays arranged".to_string());
                        })
                        .map_err(Into::into),
                    Action::Save(slot) => manager
                        .save_favorite(slot)
                        .map(|()| {
                            favorite_slots[usize::from(slot == Slot::B)] = true;
                            notice = Some(format!("Saved Favorite {slot:?}"));
                        })
                        .map_err(Into::into),
                    Action::Restore(slot) => manager
                        .restore_favorite(slot)
                        .map(|next| {
                            if let Some(favorite) = next {
                                pending = Some((favorite, Instant::now(), slot));
                                notice = Some(format!("Switching mode for Favorite {slot:?}…"));
                            } else {
                                notice = Some(format!("Applied Favorite {slot:?}"));
                            }
                        })
                        .map_err(Into::into),
                    Action::Logs => open_logs(&manager),
                };
                error = result
                    .err()
                    .map(|e| short_message(&e.to_string()))
                    .or(notice);
            }
            if let Err(problem) = manager.tick() {
                error = Some(short_message(&problem.to_string()));
            }
            if let Some((favorite, started, slot)) = pending.take() {
                if started.elapsed() >= Duration::from_secs(60) {
                    error =
                        Some("Timed out waiting for the display to restore this favorite".into());
                } else {
                    match manager.finish_favorite(&favorite) {
                        Ok(true) => error = Some(format!("Applied Favorite {slot:?}")),
                        Ok(false) => pending = Some((favorite, started, slot)),
                        Err(problem) => error = Some(short_message(&problem.to_string())),
                    }
                }
            }
            if ui.target.ivars().panicked.get() {
                error = Some("Menu action failed; stopping safely".into());
            }
            if quitting && manager.is_quiescent() && !retry_cleanup {
                match manager.shutdown() {
                    Ok(()) => return true,
                    Err(problem) => {
                        error = Some(short_message(&problem.to_string()));
                        retry_cleanup = true;
                    }
                }
            }
            if vendor_checked.elapsed() >= Duration::from_secs(2) {
                vendor_active = vendor_running();
                vendor_checked = Instant::now();
            }
            ui.update(
                &manager,
                error.as_deref(),
                quitting,
                retry_cleanup,
                favorite_slots,
                vendor_active,
            );
            // No RefCell or manager borrow crosses sendEvent: Objective-C menu
            // callbacks enqueue bounded intents only, then this loop consumes them.
            let until = NSDate::dateWithTimeIntervalSinceNow(0.25);
            if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&until),
                unsafe { NSDefaultRunLoopMode },
                true,
            ) {
                app.sendEvent(&event);
            }
            app.updateWindows();
            false
        });
        if done {
            break;
        }
    }
    autoreleasepool(|_| {
        drop(ui);
        drop(app);
    });
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn access_warning_only_marks_a_blocked_start() {
        assert!(show_access_warning(true, false, false, &State::Stopped));
        assert!(!show_access_warning(false, false, false, &State::Stopped));
        assert!(!show_access_warning(true, true, false, &State::Stopped));
        assert!(!show_access_warning(true, false, true, &State::Stopped));
        assert!(!show_access_warning(true, false, false, &State::Running));
        assert!(!show_access_warning(
            true,
            false,
            false,
            &State::WaitingForDock
        ));
    }

    #[test]
    fn start_never_prompts_and_checks_external_owner_first() {
        assert_eq!(
            start_decision(true, || panic!("unexpected preflight")),
            StartDecision::VendorBusy
        );
        for _ in 0..3 {
            assert_eq!(start_decision(false, || false), StartDecision::NeedsAccess);
        }
        assert_eq!(start_decision(false, || true), StartDecision::Start);
        let actions = Actions::default();
        actions.choose(1);
        assert_eq!(actions.pending.take(), Some(Action::Start));
        actions.choose(15);
        assert_eq!(actions.pending.take(), Some(Action::Access));
    }

    #[test]
    #[ignore = "requires a running DisplayLink Manager, reads app inventory only"]
    fn live_detects_displaylink_manager() {
        assert!(autoreleasepool(|_| vendor_running()));
    }

    #[test]
    fn menu_messages_are_bounded_and_single_line() {
        let message = short_message(&format!("a\nb{}", "é".repeat(1000)));
        assert_eq!(message.chars().count(), 160);
        assert!(!message.contains('\n'));
    }
    #[test]
    fn menu_shows_points_and_marks_temporary_fallback() {
        let quality = DesktopSizes::new((3840, 2160), Some(2304), Scale::Points1692);
        assert_eq!(
            size_label(quality, Scale::Points1692).as_deref(),
            Some("3008 × 1692 · HiDPI")
        );
        let smooth = DesktopSizes::new((2560, 1440), Some(2304), quality.requested);
        assert!(size_label(smooth, Scale::Points1692).is_none());
        assert_eq!(
            size_label(smooth, Scale::Automatic).as_deref(),
            Some("Automatic · 2304 × 1296 (temporary)")
        );
        assert_eq!(
            size_label(smooth, Scale::Native).as_deref(),
            Some("2560 × 1440 · Native")
        );
    }

    #[test]
    fn arrangement_and_favorites_have_separate_menu_actions() {
        let actions = Actions::default();
        for (tag, expected) in [
            (30, Action::Mode(PreferredMode::Automatic)),
            (4, Action::Mode(PreferredMode::Quality)),
            (5, Action::Mode(PreferredMode::Smooth)),
            (19, Action::Mode(PreferredMode::Efficiency)),
            (16, Action::Output(DockOutput::Auto)),
            (17, Action::Output(DockOutput::Zero)),
            (18, Action::Output(DockOutput::One)),
            (20, Action::Size(Scale::Automatic)),
            (25, Action::Size(Scale::Points1692)),
            (26, Action::Size(Scale::Native)),
            (8, Action::Arrange),
            (9, Action::Row(false)),
            (10, Action::Row(true)),
            (11, Action::Save(Slot::A)),
            (12, Action::Restore(Slot::A)),
            (13, Action::Save(Slot::B)),
            (14, Action::Restore(Slot::B)),
        ] {
            actions.choose(tag);
            assert_eq!(actions.pending.take(), Some(expected));
        }
        actions.choose(7);
        actions.choose(12);
        assert_eq!(actions.pending.take(), None);
    }
    #[test]
    fn quit_intent_is_sticky_and_still_allows_cleanup_retry() {
        let actions = Actions::default();
        actions.choose(1);
        assert_eq!(actions.pending.get(), Some(Action::Start));
        actions.choose(7);
        actions.choose(1);
        assert!(actions.quitting.get());
        assert_eq!(actions.pending.get(), None);
        actions.choose(3);
        assert_eq!(actions.pending.get(), Some(Action::Retry));
        actions.choose(6);
        assert_eq!(actions.pending.get(), Some(Action::Logs));
    }
}
