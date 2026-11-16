use crate::Args;
use dockcap_manager::{Manager, PreferredMode, State};
use objc2::rc::{autoreleasepool, Retained};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSEventMask, NSMenu, NSMenuItem, NSStatusBar,
    NSStatusItem, NSWorkspace,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSObject, NSObjectProtocol, NSString, NSURL};
use std::{
    cell::Cell,
    panic::{catch_unwind, AssertUnwindSafe},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Start,
    Stop,
    Retry,
    Native4k60,
    Smooth1440p120,
    Logs,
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
            4 => Some(Action::Native4k60),
            5 => Some(Action::Smooth1440p120),
            6 => Some(Action::Logs),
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
    stop: bool,
    retry: bool,
    retry_cleanup: bool,
    quitting: bool,
    mode: PreferredMode,
}
struct MenuBar {
    bar: Retained<NSStatusBar>,
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    target: Retained<DockCaptureMenuTarget>,
    state: Retained<NSMenuItem>,
    detail: Retained<NSMenuItem>,
    start: Retained<NSMenuItem>,
    stop: Retained<NSMenuItem>,
    retry: Retained<NSMenuItem>,
    native: Retained<NSMenuItem>,
    smooth: Retained<NSMenuItem>,
    actions: Vec<Retained<NSMenuItem>>,
    last_view: Option<MenuView>,
}
impl MenuBar {
    fn new(mtm: MainThreadMarker) -> Result<Self> {
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(-1.0);
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("RustDisplay"));
        menu.setAutoenablesItems(false);
        let target = DockCaptureMenuTarget::new(mtm);
        let make = |title: &str, tag: Option<isize>| {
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
            menu.addItem(&item);
            item
        };
        let state = make("RustDisplay", None);
        let detail = make("Initializing controller…", None);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let start = make("Start", Some(1));
        let stop = make("Stop", Some(2));
        let retry = make("Retry Connection", Some(3));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let native = make("4K · 60 Hz", Some(4));
        let smooth = make("1440p · 120 Hz", Some(5));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let logs = make("Open Logs", Some(6));
        let quit = make("Quit RustDisplay", Some(7));
        let actions = vec![
            start.clone(),
            stop.clone(),
            retry.clone(),
            native.clone(),
            smooth.clone(),
            logs,
            quit,
        ];
        if let Some(button) = item.button(mtm) {
            button.setTitle(&NSString::from_str("RD"));
            button.setToolTip(Some(&NSString::from_str("RustDisplay")));
        } else {
            bar.removeStatusItem(&item);
            return Err("status bar button unavailable".into());
        }
        item.setMenu(Some(&menu));
        Ok(Self {
            bar,
            item,
            menu,
            target,
            state,
            detail,
            start,
            stop,
            retry,
            native,
            smooth,
            actions,
            last_view: None,
        })
    }
    fn update(
        &mut self,
        manager: &Manager,
        error: Option<&str>,
        quitting: bool,
        retry_cleanup: bool,
    ) {
        let snapshot = manager.snapshot();
        let label = if retry_cleanup {
            "Quit cleanup needs attention"
        } else if quitting {
            "Stopping before quitting…"
        } else {
            match snapshot.state {
                State::Stopped => "Stopped",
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
            detail: short_message(error.unwrap_or(&snapshot.message)),
            start: !quitting && !snapshot.enabled,
            stop: !quitting && (snapshot.enabled || snapshot.child_id.is_some()),
            retry: retry_cleanup || (!quitting && snapshot.enabled),
            retry_cleanup,
            quitting,
            mode: snapshot.mode,
        };
        // Compare rendered facts, not PID/log-path noise. Idle ticks create no
        // Foundation strings and do not mutate native menu controls.
        if self.last_view.as_ref() == Some(&view) {
            return;
        }
        self.state.setTitle(&NSString::from_str(view.label));
        self.detail.setTitle(&NSString::from_str(&view.detail));
        self.start.setEnabled(view.start);
        self.stop.setEnabled(view.stop);
        self.retry.setTitle(&NSString::from_str(if retry_cleanup {
            "Retry Quit Cleanup"
        } else {
            "Retry Connection"
        }));
        self.retry.setEnabled(view.retry);
        self.native.setEnabled(!quitting);
        self.smooth.setEnabled(!quitting);
        self.native
            .setState(if snapshot.mode == PreferredMode::Native4k60 {
                1
            } else {
                0
            });
        self.smooth
            .setState(if snapshot.mode == PreferredMode::Smooth1440p120 {
                1
            } else {
                0
            });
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
fn open_screen_recording_settings() {
    if let Some(url) = NSURL::URLWithString(&NSString::from_str(SCREEN_RECORDING_PANE)) {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}
fn start_capture(manager: &mut Manager) -> Result<()> {
    // Permission belongs to this app's launch context, not whichever terminal
    // previously ran the same driver. This runs on explicit app launch/Start,
    // outside manager retries. Request in the actual app context so macOS can
    // register its identity without selecting a potentially stale bundle copy.
    if !dockcap::capture::has_screen_recording_access()
        && !dockcap::capture::request_screen_recording_access()
    {
        // The system prompt appears only once per identity; this reaches the switch every time.
        open_screen_recording_settings();
        return Err("Screen Recording permission required: enable RustDisplay in System Settings, then Quit & Reopen".into());
    }
    manager.start();
    Ok(())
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
    let mut error = if args.paused {
        None
    } else {
        start_capture(&mut manager)
            .err()
            .map(|e| short_message(&e.to_string()))
    };
    let mut quitting = false;
    let mut retry_cleanup = false;
    loop {
        let done = autoreleasepool(|_| {
            if ui.target.ivars().quitting.get() && !quitting {
                quitting = true;
                if let Err(problem) = manager.stop() {
                    error = Some(short_message(&problem.to_string()));
                }
            }
            if let Some(action) = ui.target.ivars().pending.take() {
                let result: Result<()> = match action {
                    Action::Start => start_capture(&mut manager),
                    Action::Stop => manager.stop().map_err(Into::into),
                    Action::Retry => {
                        if quitting {
                            retry_cleanup = false;
                            manager.stop().map_err(Into::into)
                        } else {
                            manager.retry();
                            Ok(())
                        }
                    }
                    Action::Native4k60 => manager
                        .select_mode(PreferredMode::Native4k60)
                        .map_err(Into::into),
                    Action::Smooth1440p120 => manager
                        .select_mode(PreferredMode::Smooth1440p120)
                        .map_err(Into::into),
                    Action::Logs => open_logs(&manager),
                };
                error = result.err().map(|e| short_message(&e.to_string()));
            }
            if let Err(problem) = manager.tick() {
                error = Some(short_message(&problem.to_string()));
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
            ui.update(&manager, error.as_deref(), quitting, retry_cleanup);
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
    fn menu_messages_are_bounded_and_single_line() {
        let message = short_message(&format!("a\nb{}", "é".repeat(1000)));
        assert_eq!(message.chars().count(), 160);
        assert!(!message.contains('\n'));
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
