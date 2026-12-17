//! Bounded, explicitly owned driver supervision. This crate has no UI or AppKit.
use dockcap::{
    displaylink::scaling::{self, DesktopSizes, Preferences, Scale},
    driver_event::SourceLayout,
    layout::Identity,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
mod favorites;
#[cfg(target_os = "macos")]
pub use favorites::{Favorite, Slot};

const LOG_LIMIT: u64 = 2 * 1024 * 1024;
const GRACE: Duration = Duration::from_secs(15);
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(1);
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub struct Error(pub String);
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}
fn error(value: impl std::fmt::Display) -> Error {
    Error(value.to_string().chars().take(512).collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum PreferredMode {
    // Keep existing settings and favorites readable by the installed version.
    #[default]
    Automatic,
    #[serde(rename = "Native4k60")]
    Quality,
    #[serde(rename = "Smooth1440p120")]
    Smooth,
    Efficiency,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DockOutput {
    #[default]
    Auto,
    Zero,
    One,
}

impl DockOutput {
    fn argument(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Zero => "0",
            Self::One => "1",
        }
    }

    fn load(dir: &Path) -> Result<Self> {
        match bounded_read(&dir.join("dock-output.json"), 128) {
            Ok(bytes) if bytes.len() <= 128 => serde_json::from_slice(&bytes).map_err(error),
            Ok(_) => Err(error("Dock output preference too large")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::Auto),
            Err(e) => Err(error(e)),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Stopped,
    Discovering,
    WaitingForDock,
    Starting,
    Running,
    Stopping,
    Backoff,
    Refused,
}
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub state: State,
    pub mode: PreferredMode,
    pub output: DockOutput,
    pub desktop: Option<(Identity, DesktopSizes)>,
    pub enabled: bool,
    pub message: String,
    pub child_id: Option<u32>,
    pub serial: Option<String>,
    pub log_path: PathBuf,
}

#[derive(Clone, Debug)]
struct Device {
    registry: u64,
    serial: Option<String>,
}
fn select(devices: &[Device], serial: Option<&str>) -> Result<Option<Device>> {
    if devices.len() > 1 {
        return Err(error(
            "Multiple compatible Dell docks; automatic selection refused",
        ));
    }
    let Some(device) = devices.first() else {
        return Ok(None);
    };
    let Some(identity) = device
        .serial
        .as_deref()
        .filter(|s| !s.trim().is_empty() && s.len() <= 256 && !s.contains(['\n', '\r', '\0']))
    else {
        return Err(error(
            "Dell dock has no usable stable serial; automatic startup refused",
        ));
    };
    if serial.is_some_and(|selected| selected != identity) {
        return Err(error(
            "Connected Dell serial differs from the selected dock",
        ));
    }
    Ok(Some(device.clone()))
}
#[cfg(target_os = "macos")]
fn discover() -> Result<Vec<Device>> {
    Ok(dockcap::displaylink::usb::devices()
        .map_err(error)?
        .into_iter()
        .filter(|d| d.vendor_id() == 0x17e9 && d.product_id() == 0x6013)
        .take(2)
        .map(|d| Device {
            registry: d.registry_entry_id(),
            serial: d.serial_number().map(str::to_owned),
        })
        .collect())
}
#[cfg(not(target_os = "macos"))]
fn discover() -> Result<Vec<Device>> {
    Err(error("Native Dell discovery requires macOS"))
}

#[cfg(unix)]
fn instance_lock(dir: &Path) -> Result<File> {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("manager.lock"))
        .map_err(error)?;
    // SAFETY: a live owned descriptor; LOCK_EX(2)|LOCK_NB(4) from sys/file.h.
    // Kernel ownership follows this open file description, never a remembered PID.
    if unsafe { flock(file.as_raw_fd(), 2 | 4) } != 0 {
        return Err(error(format!(
            "Manager lock unavailable: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(file)
}
#[cfg(not(unix))]
fn instance_lock(_: &Path) -> Result<File> {
    Err(error("Manager requires Unix file ownership"))
}
fn bounded_read(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(max as usize + 1);
    File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    version: u8,
    dock_serial: Option<String>,
    preferred_mode: PreferredMode,
}
fn validate_settings(settings: &Settings) -> Result<()> {
    if settings.version != 1 {
        return Err(error("Unsupported manager settings version"));
    }
    if let Some(serial) = &settings.dock_serial {
        select(
            &[Device {
                registry: 0,
                serial: Some(serial.clone()),
            }],
            None,
        )?;
    }
    Ok(())
}
fn load_settings(dir: &Path) -> Result<Settings> {
    match bounded_read(&dir.join("settings.json"), 4096) {
        Ok(bytes) => {
            if bytes.len() > 4096 {
                return Err(error("Manager settings exceed4096bytes"));
            }
            let settings: Settings = serde_json::from_slice(&bytes).map_err(error)?;
            validate_settings(&settings)?;
            Ok(settings)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let legacy = dir.join("selected-dock-serial");
            let serial = match bounded_read(&legacy, 256) {
                Ok(bytes) if bytes.len() <= 256 => Some(String::from_utf8(bytes).map_err(error)?),
                Ok(_) => return Err(error("Legacy serial exceeds256bytes")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(error(e)),
            };
            let settings = Settings {
                version: 1,
                dock_serial: serial,
                preferred_mode: PreferredMode::default(),
            };
            validate_settings(&settings)?;
            if settings.dock_serial.is_some() {
                // Keep the original bytes as migration backup; never overwrite a previous backup.
                let backup = dir.join("selected-dock-serial.bak");
                if backup.exists() {
                    return Err(error(
                        "Legacy serial backup already exists; migration refused",
                    ));
                }
                save_settings(dir, &settings)?;
                fs::rename(&legacy, backup).map_err(error)?;
            }
            Ok(settings)
        }
        Err(e) => Err(error(e)),
    }
}
fn save_settings(dir: &Path, settings: &Settings) -> Result<()> {
    validate_settings(settings)?;
    let bytes = serde_json::to_vec(settings).map_err(error)?;
    replace_json(dir, "settings.json", &bytes, 4096)
}
fn replace_json(dir: &Path, name: &str, bytes: &[u8], limit: u64) -> Result<()> {
    if bytes.len() as u64 > limit {
        return Err(error("Settings too large"));
    }
    let target = dir.join(name);
    let temporary = dir.join(format!("{name}.new"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(error)?;
    let result = (|| {
        file.write_all(bytes).map_err(error)?;
        file.sync_all().map_err(error)?;
        match bounded_read(&target, limit) {
            Ok(previous) if previous.len() as u64 <= limit => {
                let backup_new = dir.join(format!("{name}.bak.new"));
                let mut backup = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&backup_new)
                    .map_err(error)?;
                let backup_result = (|| {
                    backup.write_all(&previous).map_err(error)?;
                    backup.sync_all().map_err(error)?;
                    fs::rename(&backup_new, dir.join(format!("{name}.bak"))).map_err(error)?;
                    Ok(())
                })();
                if backup_result.is_err() {
                    let _ = fs::remove_file(backup_new);
                }
                backup_result?;
            }
            Ok(_) => return Err(error("Existing settings exceed size limit")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(error(e)),
        }
        fs::rename(&temporary, target).map_err(error)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

struct Log {
    path: PathBuf,
    file: File,
    bytes: u64,
}
impl Log {
    fn new(path: PathBuf) -> io::Result<Self> {
        let mut log = Self {
            file: OpenOptions::new().create(true).append(true).open(&path)?,
            bytes: fs::metadata(&path)?.len(),
            path,
        };
        if log.bytes > LOG_LIMIT {
            log.rotate()?;
        }
        Ok(log)
    }
    fn rotate(&mut self) -> io::Result<()> {
        let previous = self.path.with_extension("previous.log");
        match fs::remove_file(&previous) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        fs::rename(&self.path, previous)?;
        self.file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&self.path)?;
        self.bytes = 0;
        Ok(())
    }
    fn write(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.bytes == LOG_LIMIT {
                self.rotate()?;
            }
            let len = bytes.len().min((LOG_LIMIT - self.bytes) as usize);
            self.file.write_all(&bytes[..len])?;
            self.bytes += len as u64;
            bytes = &bytes[len..];
        }
        Ok(())
    }
}
fn reader(
    mut pipe: impl Read + Send + 'static,
    log: Arc<Mutex<Log>>,
) -> io::Result<JoinHandle<Result<()>>> {
    thread::Builder::new()
        .name("dockcap-log".into())
        .spawn(move || {
            let mut buffer = [0; 8192];
            // A broken log must never stop draining a child's pipe.
            let mut failure = None;
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        if failure.is_none() {
                            match log.lock() {
                                Ok(mut log) => {
                                    if let Err(e) = log.write(&buffer[..n]) {
                                        failure = Some(error(e));
                                    }
                                }
                                Err(e) => failure = Some(error(e)),
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                    Err(e) => {
                        failure = Some(error(e));
                        break;
                    }
                }
            }
            failure.map_or(Ok(()), Err)
        })
}

#[derive(Default)]
struct Events {
    source: Option<u32>,
    layout: Option<dockcap::driver_event::SourceLayout>,
    ready: bool,
    failed: bool,
    output_issue: Option<&'static str>,
    completed_frames: u64,
}

use dockcap::driver_event::{DriverEvent, Lifecycle, MAX_EVENT_BYTES};
fn event_reader(
    mut pipe: impl Read + Send + 'static,
    events: Arc<Mutex<Events>>,
) -> io::Result<JoinHandle<Result<()>>> {
    thread::Builder::new()
        .name("dockcap-events".into())
        .spawn(move || {
            let mut bytes = [0; 4096];
            let mut line = Vec::with_capacity(MAX_EVENT_BYTES);
            let mut oversized = false;
            loop {
                let n = match pipe.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(error(e)),
                };
                for &byte in &bytes[..n] {
                    if byte == b'\n' {
                        if !oversized {
                            if let Ok(event) = std::str::from_utf8(&line)
                                .map_err(error)
                                .and_then(|line| DriverEvent::from_json_line(line).map_err(error))
                            {
                                let mut state = events.lock().map_err(error)?;
                                match event.event {
                                    Lifecycle::Layout => {
                                        if state.ready && state.source == event.source_id {
                                            state.layout = event.layout;
                                        }
                                    }
                                    Lifecycle::OutputAmbiguous => state.output_issue = Some("Two dock monitors found. Choose Dock Output 0 or 1."),
                                    Lifecycle::OutputMissing => state.output_issue = Some("No monitor detected on the selected dock output."),
                                    Lifecycle::NativeOutput => state.output_issue = Some("macOS already drives this monitor over DisplayPort. No duplicate desktop was created."),
                                    Lifecycle::NoTiming => state.output_issue = Some("No supported display timing. Check the monitor settings or open logs."),
                                    Lifecycle::Ready => {
                                        state.output_issue = None;
                                        state.source = event.source_id;
                                        state.layout = None;
                                        state.ready = true;
                                        state.completed_frames =
                                            event.completed_frames.unwrap_or(0);
                                    }
                                    Lifecycle::Progress => {
                                        state.completed_frames = event.completed_frames.unwrap_or(0)
                                    }
                                    Lifecycle::Failed => state.failed = true,
                                    Lifecycle::Stopped => state.ready = false,
                                }
                            }
                        }
                        line.clear();
                        oversized = false;
                    } else if line.len() < MAX_EVENT_BYTES {
                        line.push(byte);
                    } else {
                        oversized = true;
                    }
                }
            }
            Ok(())
        })
}
struct Owned {
    registry: u64,
    child: Child,
    readers: Vec<JoinHandle<Result<()>>>,
    events: Arc<Mutex<Events>>,
    started: Instant,
    stopping: Option<Instant>,
    reaped: bool,
    exit_success: bool,
}
impl Owned {
    fn request_stop(&mut self, now: Instant) -> Result<()> {
        if self.stopping.is_none() {
            self.stopping = Some(now);
            if let Some(mut input) = self.child.stdin.take() {
                match input.write_all(b"\n") {
                    Ok(()) => (),
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => (),
                    Err(e) => return Err(error(e)),
                }
            }
        }
        Ok(())
    }
    fn poll(&mut self, now: Instant) -> Result<Option<bool>> {
        if !self.reaped {
            match self.child.try_wait().map_err(error)? {
                Some(exit) => {
                    self.reaped = true;
                    self.exit_success = exit.success();
                }
                None => {
                    if self
                        .stopping
                        .is_some_and(|start| now.duration_since(start) >= GRACE)
                    {
                        self.child.kill().map_err(error)?;
                    }
                    return Ok(None);
                }
            }
        }
        let mut failure = None;
        let mut i = 0;
        while i < self.readers.len() {
            if self.readers[i].is_finished() {
                match self.readers.swap_remove(i).join() {
                    Ok(Ok(())) => (),
                    Ok(Err(e)) => failure = Some(e),
                    Err(_) => failure = Some(error("Log reader panicked")),
                }
            } else {
                i += 1;
            }
        }
        if let Some(e) = failure {
            return Err(e);
        }
        Ok(self.readers.is_empty().then_some(self.exit_success))
    }
}

use std::sync::atomic::{AtomicBool, Ordering};
static PROCESS_ACTIVE: AtomicBool = AtomicBool::new(false);
static REAPER_ACTIVE: AtomicBool = AtomicBool::new(false);
static REAPER_HANDLE: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static QUARANTINE: Mutex<Option<Cleanup>> = Mutex::new(None);
struct ProcessGuard;
impl ProcessGuard {
    fn acquire() -> Result<Self> {
        PROCESS_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                error("A manager or retained cleanup owner already exists in this process")
            })?;
        Ok(Self)
    }
}
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        PROCESS_ACTIVE.store(false, Ordering::Release);
    }
}
struct Cleanup {
    owned: Option<Owned>,
    discovery: Option<JoinHandle<Result<Vec<Device>>>>,
    _instance: Option<File>,
    _process_guard: Option<ProcessGuard>,
}
fn start_reaper() {
    let mut handle = REAPER_HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    if handle.as_ref().is_some_and(|h| h.is_finished()) {
        let _ = handle.take().unwrap().join();
        REAPER_ACTIVE.store(false, Ordering::Release);
    }
    if handle.is_some() {
        return;
    }
    let occupied = QUARANTINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    if !occupied || REAPER_ACTIVE.swap(true, Ordering::AcqRel) {
        return;
    }
    // The only retained slot exists before admission. A failed thread spawn cannot
    // drop its resources, and a later Manager::new retries reaper admission.
    match thread::Builder::new()
        .name("dockcap-cleanup".into())
        .spawn(|| {
            loop {
                {
                    let mut slot = QUARANTINE.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(cleanup) = slot.as_mut() else {
                        REAPER_ACTIVE.store(false, Ordering::Release);
                        return;
                    };
                    if let Some(owned) = cleanup.owned.as_mut() {
                        // Drop is terminal for this owner. Only this exact Child may be killed.
                        if !owned.reaped {
                            let _ = owned.child.kill();
                        }
                        if matches!(owned.poll(Instant::now()), Ok(Some(_))) {
                            cleanup.owned = None;
                        }
                    }
                    if cleanup.discovery.as_ref().is_some_and(|h| h.is_finished()) {
                        let _ = cleanup.discovery.take().unwrap().join();
                    }
                    if cleanup.owned.is_none() && cleanup.discovery.is_none() {
                        *slot = None;
                        REAPER_ACTIVE.store(false, Ordering::Release);
                        return;
                    }
                }
                thread::sleep(Duration::from_millis(250));
            }
        }) {
        Ok(worker) => *handle = Some(worker),
        Err(_) => {
            REAPER_ACTIVE.store(false, Ordering::Release);
        }
    }
}

const SIZE_FILE: &str = "desktop-sizes.json";

fn load_sizes(dir: &Path) -> Result<Preferences> {
    match bounded_read(&dir.join(SIZE_FILE), scaling::SIZES_LIMIT as u64) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Preferences::new()),
        other => scaling::parse_preferences(&other.map_err(error)?).map_err(error),
    }
}

fn save_sizes(dir: &Path, sizes: &Preferences) -> Result<()> {
    let bytes = serde_json::to_vec(sizes).map_err(error)?;
    scaling::parse_preferences(&bytes).map_err(error)?;
    replace_json(dir, SIZE_FILE, &bytes, scaling::SIZES_LIMIT as u64)
}

pub struct Manager {
    sizes: Preferences,
    instance: Option<File>,
    process_guard: Option<ProcessGuard>,
    cli_path: PathBuf,
    data_dir: PathBuf,
    log: Arc<Mutex<Log>>,
    log_path: PathBuf,
    enabled: bool,
    mode: PreferredMode,
    output: DockOutput,
    serial: Option<String>,
    state: State,
    message: String,
    owned: Option<Owned>,
    discovery: Option<JoinHandle<Result<Vec<Device>>>>,
    devices: Vec<Device>,
    last_discovery: Option<Instant>,
    discovery_valid: bool,
    retry_at: Instant,
    failures: u32,
}
impl Manager {
    pub fn new(cli_path: PathBuf, data_dir: PathBuf) -> Result<Self> {
        start_reaper();
        let process_guard = ProcessGuard::acquire()?;
        fs::create_dir_all(&data_dir).map_err(error)?;
        let instance = instance_lock(&data_dir)?;
        let settings = load_settings(&data_dir)?;
        let output = DockOutput::load(&data_dir)?;
        let log_path = data_dir.join("driver.log");
        let log = Arc::new(Mutex::new(Log::new(log_path.clone()).map_err(error)?));
        Ok(Self {
            sizes: load_sizes(&data_dir)?,
            instance: Some(instance),
            process_guard: Some(process_guard),
            cli_path,
            data_dir,
            log,
            log_path,
            enabled: false,
            mode: settings.preferred_mode,
            output,
            serial: settings.dock_serial,
            state: State::Stopped,
            message: String::new(),
            owned: None,
            discovery: None,
            devices: Vec::new(),
            last_discovery: None,
            discovery_valid: false,
            retry_at: Instant::now(),
            failures: 0,
        })
    }
    pub fn start(&mut self) {
        self.enabled = true;
        self.reset_backoff();
    }
    pub fn stop(&mut self) -> Result<()> {
        self.enabled = false;
        self.state = State::Stopping;
        if let Some(owned) = self.owned.as_mut() {
            owned.request_stop(Instant::now())?;
        } else {
            self.state = State::Stopped;
        }
        Ok(())
    }
    fn reset_backoff(&mut self) {
        self.retry_at = Instant::now();
        self.failures = 0;
        self.last_discovery = None;
    }
    /// Explicit reconnect also retrains a link that still acknowledges USB
    /// transfers. Keep ownership until tick has reaped the driver and readers.
    pub fn retry(&mut self) -> Result<()> {
        self.reset_backoff();
        if let Some(owned) = self.owned.as_mut() {
            self.state = State::Stopping;
            owned.request_stop(Instant::now())?;
        }
        Ok(())
    }
    pub fn select_output(&mut self, output: DockOutput) -> Result<()> {
        if self.output != output {
            replace_json(
                &self.data_dir,
                "dock-output.json",
                &serde_json::to_vec(&output).map_err(error)?,
                128,
            )?;
            self.output = output;
            self.retry()?;
        }
        Ok(())
    }
    fn active_layout(&self) -> Option<(u32, SourceLayout)> {
        let child = self.owned.as_ref()?;
        if self.state != State::Running || child.reaped || child.stopping.is_some() {
            return None;
        }
        let events = child.events.try_lock().ok()?;
        if !events.ready || events.failed {
            return None;
        }
        Some((events.source?, events.layout.clone()?))
    }

    pub fn select_scale(&mut self, expected: &Identity, scale: Scale) -> Result<()> {
        let (_, layout) = self
            .active_layout()
            .filter(|(_, l)| {
                &l.identity == expected && l.sizes.is_some_and(|s| s.choice(scale).is_some())
            })
            .ok_or_else(|| error("Display or available sizes changed. Reopen the menu"))?;
        self.select_preferences(self.mode, Some((&layout.identity, scale)))
    }

    pub fn select_mode(&mut self, mode: PreferredMode) -> Result<()> {
        self.select_preferences(mode, None)
    }

    // A favorite may change both properties. Persist them before requesting
    // a single driver restart, and roll back the first write if the second fails.
    fn select_preferences(
        &mut self,
        mode: PreferredMode,
        size: Option<(&Identity, Scale)>,
    ) -> Result<()> {
        let mut sizes = self.sizes.clone();
        if let Some((id, scale)) = size {
            if scale == Scale::Automatic {
                sizes.remove(id);
            } else {
                sizes.insert(id.clone(), scale);
            }
        }
        let changed = self.sizes != sizes;
        if !changed && mode == self.mode {
            return Ok(());
        }
        if changed {
            save_sizes(&self.data_dir, &sizes)?;
        }
        if self.mode != mode {
            if let Err(problem) = save_settings(
                &self.data_dir,
                &Settings {
                    version: 1,
                    dock_serial: self.serial.clone(),
                    preferred_mode: mode,
                },
            ) {
                if changed {
                    save_sizes(&self.data_dir, &self.sizes)?;
                }
                return Err(problem);
            }
        }
        self.mode = mode;
        self.sizes = sizes;
        self.retry()
    }
    pub fn is_quiescent(&self) -> bool {
        self.owned.is_none() && self.discovery.is_none()
    }
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }
    pub fn snapshot(&self) -> Snapshot {
        let layout = self.active_layout().map(|(_, layout)| layout);
        Snapshot {
            state: self.state.clone(),
            mode: self.mode,
            output: self.output,
            enabled: self.enabled,
            message: layout
                .as_ref()
                .and_then(|l| l.output.clone())
                .unwrap_or_else(|| self.message.clone()),
            desktop: layout.and_then(|l| Some((l.identity, l.sizes?))),
            child_id: self
                .owned
                .as_ref()
                .filter(|o| !o.reaped)
                .map(|o| o.child.id()),
            serial: self.serial.clone(),
            log_path: self.log_path.clone(),
        }
    }
    fn backoff(&mut self, message: impl std::fmt::Display, now: Instant) {
        self.message = error(message).0;
        self.failures = self.failures.saturating_add(1);
        self.retry_at = now + Duration::from_secs((1u64 << self.failures.min(5)).min(30));
        self.state = State::Backoff;
    }
    pub fn tick(&mut self) -> Result<()> {
        let now = Instant::now();
        if let Some(owned) = self.owned.as_mut() {
            if owned.stopping.is_none() {
                let expired = now.duration_since(owned.started) >= Duration::from_secs(60);
                let failed_or_timed_out = match owned.events.try_lock() {
                    Ok(events) => events.failed || (!events.ready && expired),
                    Err(_) => expired,
                };
                if failed_or_timed_out {
                    owned.request_stop(now)?;
                }
            }
            let was_stopping = owned.stopping.is_some();
            match owned.poll(now) {
                Ok(Some(false)) => {
                    let problem = owned
                        .events
                        .try_lock()
                        .ok()
                        .and_then(|e| e.output_issue)
                        .unwrap_or("Driver exited unsuccessfully. Open Logs for details.");
                    self.owned = None;
                    self.backoff(problem, now);
                }
                Ok(Some(true)) => {
                    self.owned = None;
                    if self.enabled && !was_stopping {
                        self.backoff("Driver exited unexpectedly", now);
                    }
                }
                Ok(None) => (),
                Err(e) => {
                    self.message = e.0;
                    self.state = State::Stopping;
                    return Ok(());
                }
            }
        }
        if self.discovery.as_ref().is_some_and(|job| job.is_finished()) {
            match self.discovery.take().unwrap().join() {
                Ok(Ok(devices)) => {
                    self.devices = devices;
                    self.discovery_valid = true;
                    self.last_discovery = Some(now);
                }
                Ok(Err(e)) => {
                    self.discovery_valid = false;
                    self.last_discovery = Some(now);
                    self.backoff(e, now);
                }
                Err(_) => {
                    self.discovery_valid = false;
                    self.last_discovery = Some(now);
                    self.backoff("Discovery worker panicked", now);
                }
            }
            if self.discovery_valid {
                match select(&self.devices, self.serial.as_deref()) {
                    Ok(None) => {
                        if let Some(owned) = self.owned.as_mut() {
                            owned.request_stop(now)?;
                        }
                    }
                    Err(reason) => {
                        // Ambiguous/unknown identity does not revoke ownership of
                        // an already running child. Refuse admission, retain it.
                        self.message = reason.0;
                        self.state = State::Refused;
                    }
                    Ok(Some(device)) => {
                        self.state = State::Discovering;
                        if let Some(owned) = self.owned.as_mut() {
                            if owned.registry != device.registry {
                                owned.request_stop(now)?;
                            }
                        }
                    }
                }
            }
        }
        if self.enabled
            && self.discovery.is_none()
            && self
                .last_discovery
                .is_none_or(|last| now.duration_since(last) >= DISCOVERY_INTERVAL)
        {
            self.discovery = Some(
                thread::Builder::new()
                    .name("dockcap-discovery".into())
                    .spawn(discover)
                    .map_err(error)?,
            );
        }
        if let Some(owned) = self.owned.as_ref() {
            self.state = if owned.stopping.is_some() {
                State::Stopping
            } else if self.state == State::Refused {
                State::Refused
            } else if owned
                .events
                .try_lock()
                .is_ok_and(|events| events.ready && !events.failed)
            {
                State::Running
            } else {
                State::Starting
            };
            return Ok(());
        }
        if !self.enabled {
            self.state = State::Stopped;
            return Ok(());
        }
        if now < self.retry_at {
            self.state = State::Backoff;
            return Ok(());
        }
        if self.last_discovery.is_none() || self.discovery.is_some() {
            self.state = State::Discovering;
            return Ok(());
        }
        if !self.discovery_valid {
            self.state = State::Backoff;
            return Ok(());
        }
        let device = match select(&self.devices, self.serial.as_deref()) {
            Ok(Some(d)) => d,
            Ok(None) => {
                self.state = State::WaitingForDock;
                return Ok(());
            }
            Err(e) => {
                self.state = State::Refused;
                self.message = e.0;
                return Ok(());
            }
        };
        if self.serial.is_none() {
            save_settings(
                &self.data_dir,
                &Settings {
                    version: 1,
                    dock_serial: device.serial.clone(),
                    preferred_mode: self.mode,
                },
            )?;
            self.serial = device.serial;
        }
        match self.spawn(device.registry) {
            Ok(()) => {
                self.state = State::Starting;
                self.message.clear();
            }
            Err(e) => self.backoff(e, now),
        }
        Ok(())
    }
    fn spawn(&mut self, registry: u64) -> Result<()> {
        let preset = match self.mode {
            PreferredMode::Automatic => "auto",
            PreferredMode::Quality => "quality",
            PreferredMode::Smooth => "smooth",
            PreferredMode::Efficiency => "efficiency",
        };
        let child = Command::new(&self.cli_path)
            .env(
                scaling::SIZES_ENV,
                serde_json::to_string(&self.sizes).map_err(error)?,
            )
            .args([
                "displaylink",
                "drive",
                &registry.to_string(),
                self.output.argument(),
                "--seconds",
                "0",
                "--preset",
                preset,
                "--updates",
                "damage",
                "--codec-profile",
                "chroma-detail",
                "--events",
                "jsonl",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(error)?;
        // Establish ownership immediately, including thread-admission failures.
        self.owned = Some(Owned {
            registry,
            child,
            readers: Vec::with_capacity(2),
            events: Arc::new(Mutex::new(Events::default())),
            started: Instant::now(),
            stopping: None,
            reaped: false,
            exit_success: false,
        });
        let owned = self.owned.as_mut().unwrap();
        let result = (|| {
            owned.readers.push(
                event_reader(owned.child.stdout.take().unwrap(), owned.events.clone())
                    .map_err(error)?,
            );
            owned
                .readers
                .push(reader(owned.child.stderr.take().unwrap(), self.log.clone()).map_err(error)?);
            Ok(())
        })();
        if result.is_err() {
            let _ = owned.request_stop(Instant::now());
        }
        result
    }
    /// May take up to seventeen seconds. Retain this Manager and retry on failure.
    pub fn shutdown(&mut self) -> Result<()> {
        self.stop()?;
        let deadline = Instant::now() + GRACE + Duration::from_secs(2);
        loop {
            self.tick()?;
            if self.owned.is_none() && self.discovery.is_none() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(error(
                    "Cleanup incomplete; retain manager and retry shutdown",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        if self.is_quiescent() {
            return;
        }
        if self.shutdown().is_err() {
            let cleanup = Cleanup {
                owned: self.owned.take(),
                discovery: self.discovery.take(),
                _instance: self.instance.take(),
                _process_guard: self.process_guard.take(),
            };
            // ProcessGuard proves this is the only manager and therefore the only
            // producer of this fixed cleanup slot. Keep the lock until resources end.
            let mut slot = QUARANTINE.lock().unwrap_or_else(|e| e.into_inner());
            debug_assert!(slot.is_none());
            *slot = Some(cleanup);
            drop(slot);
            start_reaper();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identity_selection_refuses_unknown_ambiguous_and_changed_serial() {
        let device = Device {
            registry: 12,
            serial: Some("owned".into()),
        };
        assert!(select(&[], Some("owned")).unwrap().is_none());
        assert_eq!(
            select(std::slice::from_ref(&device), Some("owned"))
                .unwrap()
                .unwrap()
                .registry,
            12
        );
        assert!(select(std::slice::from_ref(&device), Some("other")).is_err());
        assert!(select(&[device.clone(), device], None).is_err());
        assert!(select(
            &[Device {
                registry: 1,
                serial: None
            }],
            None
        )
        .is_err());
    }
    #[test]
    fn error_text_is_bounded_at_utf8_boundaries() {
        assert_eq!(error("é".repeat(900)).0.chars().count(), 512);
    }
    static MANAGER_TEST_LOCK: Mutex<()> = Mutex::new(());
    pub(super) fn directory() -> PathBuf {
        // Parallel tests can observe the same system clock tick on macOS.
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "dockcap-manager-test-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        path
    }
    fn await_done(manager: &mut Manager) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !manager.is_quiescent() {
            manager.tick().unwrap();
            assert!(Instant::now() < deadline, "cleanup timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }
    #[test]
    fn native_output_message_survives_the_final_failed_event() {
        let input = br#"{"version":1,"event":"native_output"}
{"version":1,"event":"failed"}
"#;
        let events = Arc::new(Mutex::new(Events::default()));
        event_reader(io::Cursor::new(input), events.clone())
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        let state = events.lock().unwrap();
        assert!(state.failed);
        assert!(state.output_issue.unwrap().contains("No duplicate desktop"));
    }

    #[test]
    fn ambiguous_output_message_survives_the_final_failed_event() {
        let input = br#"{"version":1,"event":"output_ambiguous"}
{"version":1,"event":"failed"}
"#;
        let events = Arc::new(Mutex::new(Events::default()));
        event_reader(io::Cursor::new(input), events.clone())
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        let state = events.lock().unwrap();
        assert!(state.failed);
        assert!(state.output_issue.unwrap().contains("Dock Output 0 or 1"));
    }

    #[test]
    fn layout_identity_requires_matching_ready_source_and_resets_on_new_ready() {
        let identity = dockcap::layout::Identity::native("display", None, None, None).unwrap();
        let mut layout = DriverEvent::new(Lifecycle::Layout, Some(42), None);
        layout.layout = Some(dockcap::driver_event::SourceLayout {
            serial: 100,
            identity,
            output: None,
            sizes: None,
        });
        let ready = DriverEvent::new(Lifecycle::Ready, Some(42), Some(1));
        let other = DriverEvent::new(Lifecycle::Ready, Some(43), Some(1));
        for (lines, expected) in [
            (vec![&layout], false),
            (vec![&other, &layout], false),
            (vec![&ready, &layout], true),
            (vec![&ready, &layout, &other], false),
        ] {
            let mut input = Vec::new();
            for event in lines {
                serde_json::to_writer(&mut input, event).unwrap();
                input.push(b'\n');
            }
            let state = Arc::new(Mutex::new(Events::default()));
            event_reader(io::Cursor::new(input), state.clone())
                .unwrap()
                .join()
                .unwrap()
                .unwrap();
            assert_eq!(state.lock().unwrap().layout.is_some(), expected);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "reads live non-mirrored displays and writes only temporary favorites"]
    fn live_favorites_roundtrip_without_reconfiguring_displays() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        manager.enabled = true;
        manager.state = State::WaitingForDock;
        for slot in [Slot::A, Slot::B] {
            assert!(!manager.has_favorite(slot));
            manager.save_favorite(slot).unwrap();
            assert!(manager.has_favorite(slot));
        }
        let a = dir.join("favorite-a.json");
        let previous = fs::read(&a).unwrap();
        assert_eq!(previous, fs::read(dir.join("favorite-b.json")).unwrap());
        manager.save_favorite(Slot::A).unwrap();
        assert_eq!(previous, fs::read(dir.join("favorite-a.json.bak")).unwrap());
        assert!(manager.is_quiescent());
        let value: serde_json::Value = serde_json::from_slice(&previous).unwrap();
        eprintln!(
            "Favorite roundtrip: {} displays, external millihertz {:?}",
            value["layout"]["profile"]["entries"]
                .as_array()
                .unwrap()
                .len(),
            value["layout"]["rates"]
                .as_object()
                .unwrap()
                .values()
                .map(|v| &v["millihertz"])
                .collect::<Vec<_>>()
        );
        fs::write(&a, b"invalid").unwrap();
        assert!(manager.save_favorite(Slot::A).is_err());
        assert_eq!(fs::read(&a).unwrap(), b"invalid");
        drop(manager);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn log_rotation_bounds_both_files_and_guard_precedes_log_mutation() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let path = dir.join("driver.log");
        let manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        assert!(Manager::new(PathBuf::from("unused"), dir.clone()).is_err());
        {
            let mut log = manager.log.lock().unwrap();
            log.write(&vec![b'x'; LOG_LIMIT as usize * 3 + 17]).unwrap();
        }
        assert_eq!(fs::metadata(&path).unwrap().len(), 17);
        assert_eq!(
            fs::metadata(path.with_extension("previous.log"))
                .unwrap()
                .len(),
            LOG_LIMIT
        );
        assert!(manager.is_quiescent());
        drop(manager);
        let second = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        drop(second);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn owned_event_reader_bounds_oversized_input_and_requires_typed_readiness() {
        let state = Arc::new(Mutex::new(Events::default()));
        let mut input = vec![b'x'; 100_000];
        input.extend_from_slice(
            b"\n{\"version\":1,\"event\":\"ready\",\"source_id\":83,\"completed_frames\":1}\n",
        );
        event_reader(io::Cursor::new(input), state.clone())
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        let state = state.lock().unwrap();
        assert!(state.ready);
        assert_eq!(state.completed_frames, 1);
    }
    #[cfg(unix)]
    fn owned(script: &str) -> Owned {
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Owned {
            registry: 12,
            child,
            readers: Vec::new(),
            events: Arc::new(Mutex::new(Events::default())),
            started: Instant::now(),
            stopping: None,
            reaped: false,
            exit_success: false,
        }
    }
    #[cfg(unix)]
    #[test]
    fn size_change_targets_only_the_ready_panel_and_restarts_once() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        let panel = Identity::native("panel", None, None, None).unwrap();
        let other = Identity::native("different", None, None, None).unwrap();
        let child = owned("read line; exit 0");
        let sizes = DesktopSizes::new((3840, 2160), Some(2304), Scale::Automatic);
        let mut layout = DriverEvent::new(Lifecycle::Layout, Some(23), None);
        layout.layout = Some(SourceLayout {
            serial: 42,
            identity: panel.clone(),
            output: None,
            sizes: Some(sizes),
        });
        let payload = format!(
            "{}\n{}\n",
            serde_json::to_string(&DriverEvent::new(Lifecycle::Ready, Some(23), Some(1))).unwrap(),
            serde_json::to_string(&layout).unwrap()
        );
        event_reader(io::Cursor::new(payload), child.events.clone())
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        manager.owned = Some(child);
        manager.state = State::Running;
        assert_eq!(manager.snapshot().desktop, Some((panel.clone(), sizes)));
        assert!(manager.select_scale(&other, Scale::Native).is_err());
        assert!(manager.select_scale(&panel, Scale::Points900).is_err());
        manager.select_scale(&panel, Scale::Automatic).unwrap();
        assert!(!dir.join(SIZE_FILE).exists());
        assert_eq!(manager.state, State::Running);
        manager.select_scale(&panel, Scale::Points1692).unwrap();
        assert_eq!(manager.state, State::Stopping);
        assert!(manager.snapshot().desktop.is_none());
        assert!(manager.select_scale(&panel, Scale::Native).is_err());
        await_done(&mut manager);
        drop(manager);
        let mut reopened = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        assert_eq!(reopened.sizes.get(&panel), Some(&Scale::Points1692));
        assert!(!reopened.sizes.contains_key(&other));
        reopened
            .select_preferences(PreferredMode::Smooth, None)
            .unwrap();
        assert_eq!(reopened.sizes.get(&panel), Some(&Scale::Points1692));
        reopened
            .select_preferences(PreferredMode::Smooth, Some((&panel, Scale::Automatic)))
            .unwrap();
        assert!(load_sizes(&dir).unwrap().is_empty());
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_new_settings_default_to_automatic() {
        let dir = directory();
        assert_eq!(
            load_settings(&dir).unwrap().preferred_mode,
            PreferredMode::Automatic
        );
        for preferred_mode in [
            PreferredMode::Quality,
            PreferredMode::Smooth,
            PreferredMode::Efficiency,
        ] {
            save_settings(
                &dir,
                &Settings {
                    version: 1,
                    dock_serial: None,
                    preferred_mode,
                },
            )
            .unwrap();
            assert_eq!(load_settings(&dir).unwrap().preferred_mode, preferred_mode);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn combined_preset_and_size_write_rolls_back_on_failure() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        let panel = Identity::native("panel", None, None, None).unwrap();
        manager
            .select_preferences(PreferredMode::Quality, Some((&panel, Scale::Native)))
            .unwrap();
        fs::create_dir(dir.join("settings.json.new")).unwrap();
        assert!(manager
            .select_preferences(PreferredMode::Smooth, Some((&panel, Scale::Points1080)))
            .is_err());
        assert_eq!(manager.mode, PreferredMode::Quality);
        assert_eq!(manager.sizes[&panel], Scale::Native);
        assert_eq!(load_sizes(&dir).unwrap(), manager.sizes);
        drop(manager);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn explicit_retry_restarts_even_a_usb_ready_driver_and_waits_for_cleanup() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("/bin/echo"), dir.clone()).unwrap();
        manager.serial = Some("owned".into());
        let child = owned("read line; exit 0");
        child.events.lock().unwrap().ready = true;
        let old_id = child.child.id();
        manager.owned = Some(child);
        manager.start();
        manager.last_discovery = Some(Instant::now());
        manager.tick().unwrap();
        assert_eq!(manager.snapshot().state, State::Running);
        manager.retry().unwrap();
        assert!(manager.enabled);
        assert!(manager.last_discovery.is_none());
        assert_eq!(manager.snapshot().child_id, Some(old_id));
        assert_eq!(manager.snapshot().state, State::Stopping);
        let stopping = manager.owned.as_ref().unwrap().stopping.unwrap();
        manager.retry().unwrap();
        assert_eq!(manager.owned.as_ref().unwrap().stopping, Some(stopping));

        // Inject fresh discovery without accessing a real dock.
        manager.devices = vec![Device {
            registry: 99,
            serial: manager.serial.clone(),
        }];
        manager.discovery_valid = true;
        let deadline = Instant::now() + Duration::from_secs(3);
        while manager
            .owned
            .as_ref()
            .is_some_and(|driver| driver.registry == 12)
        {
            manager.last_discovery = Some(Instant::now());
            manager.tick().unwrap();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(manager.owned.as_ref().unwrap().registry, 99);
        manager.shutdown().unwrap();
        drop(manager);
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn graceful_stop_and_disappearance_reap_before_reconnect() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        manager.serial = Some("owned".into());
        manager.owned = Some(owned("read line; exit 0"));
        manager.enabled = true;
        manager.discovery = Some(thread::spawn(|| Ok(Vec::new())));
        while !manager.discovery.as_ref().unwrap().is_finished() {
            thread::yield_now();
        }
        manager.tick().unwrap();
        assert!(manager.owned.as_ref().is_none_or(|o| o.stopping.is_some()));
        manager.stop().unwrap();
        await_done(&mut manager);
        assert_eq!(manager.snapshot().state, State::Stopped);
        let reconnect = Device {
            registry: 99,
            serial: Some("owned".into()),
        };
        assert_eq!(
            select(&[reconnect], manager.serial.as_deref())
                .unwrap()
                .unwrap()
                .registry,
            99
        );
        drop(manager);
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn unexpected_exit_and_cleanup_error_retry_preserve_ownership() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        let mut child = owned("exit 7");
        child
            .readers
            .push(thread::spawn(|| Err(error("injected reader failure"))));
        manager.owned = Some(child);
        thread::sleep(Duration::from_millis(30));
        manager.tick().unwrap();
        assert!(manager.owned.is_some(), "cleanup error retains owner");
        await_done(&mut manager);
        assert!(manager.snapshot().message.contains("exited unsuccessfully"));
        drop(manager);
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn expired_grace_kills_and_reaps_only_owned_child() {
        let mut child = owned("exec sleep 30");
        child.request_stop(Instant::now() - GRACE).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if child.poll(Instant::now()).unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(child.reaped);
        assert!(child.readers.is_empty());
    }
    #[test]
    fn dock_output_selection_is_durable_and_preserves_legacy_settings() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let file = dir.join("settings.json");
        let original = br#"{"version":1,"dock_serial":"stable","preferred_mode":"Native4k60"}"#;
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, original).unwrap();
        let mut manager = Manager::new("unused".into(), dir.clone()).unwrap();
        assert_eq!(manager.mode, PreferredMode::Quality);
        assert_eq!(manager.snapshot().output, DockOutput::Auto);
        for output in [DockOutput::Zero, DockOutput::One, DockOutput::Auto] {
            manager.select_output(output).unwrap();
            assert_eq!(DockOutput::load(&dir).unwrap(), output);
            assert!(!manager.enabled);
        }
        assert_eq!(fs::read(file).unwrap(), original);
        drop(manager);
        fs::write(dir.join("dock-output.json"), b"malformed").unwrap();
        assert!(Manager::new("unused".into(), dir.clone()).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn settings_persist_mode_and_serial_and_fail_closed_with_original_bytes() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        manager.select_mode(PreferredMode::Smooth).unwrap();
        let original = fs::read(dir.join("settings.json")).unwrap();
        fs::create_dir(dir.join("settings.json.new")).unwrap();
        assert!(manager.select_mode(PreferredMode::Quality).is_err());
        assert_eq!(manager.mode, PreferredMode::Smooth);
        assert_eq!(fs::read(dir.join("settings.json")).unwrap(), original);
        fs::remove_dir(dir.join("settings.json.new")).unwrap();
        save_settings(
            &dir,
            &Settings {
                version: 1,
                dock_serial: Some("stable".into()),
                preferred_mode: manager.mode,
            },
        )
        .unwrap();
        assert_eq!(fs::read(dir.join("settings.json.bak")).unwrap(), original);
        drop(manager);
        let manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        assert_eq!(manager.mode, PreferredMode::Smooth);
        assert_eq!(manager.serial.as_deref(), Some("stable"));
        drop(manager);
        fs::write(dir.join("settings.json"), b"malformed").unwrap();
        assert!(Manager::new(PathBuf::from("unused"), dir.clone()).is_err());
        assert_eq!(fs::read(dir.join("settings.json")).unwrap(), b"malformed");
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn discovery_failure_is_unknown_and_does_not_stop_owned_driver() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        manager.owned = Some(owned("read line; exit 0"));
        manager.enabled = true;
        manager.discovery = Some(thread::spawn(|| Err(error("injected enumeration failure"))));
        while !manager.discovery.as_ref().unwrap().is_finished() {
            thread::yield_now();
        }
        manager.tick().unwrap();
        assert!(manager.owned.as_ref().unwrap().stopping.is_none());
        assert!(!manager.discovery_valid);
        manager.shutdown().unwrap();
        drop(manager);
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn dropped_manager_gracefully_reaps_and_joins_reader_without_orphaning() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        let mut child = owned("read line; exit 0");
        let finished = Arc::new(AtomicBool::new(false));
        let marker = finished.clone();
        child.readers.push(thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            marker.store(true, Ordering::Release);
            Ok(())
        }));
        manager.owned = Some(child);
        drop(manager);
        assert!(finished.load(Ordering::Acquire));
        let manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        drop(manager);
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn terminal_cleanup_slot_retains_guard_and_retries_mixed_reader_failure() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        let mut child = owned("read line; exit 0");
        child
            .readers
            .push(thread::spawn(|| Err(error("injected cleanup error"))));
        *QUARANTINE.lock().unwrap() = Some(Cleanup {
            owned: Some(child),
            discovery: None,
            _instance: manager.instance.take(),
            _process_guard: manager.process_guard.take(),
        });
        drop(manager);
        assert!(ProcessGuard::acquire().is_err());
        start_reaper();
        let deadline = Instant::now() + Duration::from_secs(3);
        while PROCESS_ACTIVE.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        start_reaper();
        assert!(QUARANTINE.lock().unwrap().is_none());
        let manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        drop(manager);
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn ambiguous_or_unknown_identity_retains_known_child_and_refuses_admission() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        manager.serial = Some("owned".into());
        manager.owned = Some(owned("read line; exit 0"));
        manager.enabled = true;
        let id = manager.owned.as_ref().unwrap().child.id();
        for devices in [
            vec![Device {
                registry: 12,
                serial: None,
            }],
            vec![
                Device {
                    registry: 12,
                    serial: Some("owned".into()),
                },
                Device {
                    registry: 99,
                    serial: Some("other".into()),
                },
            ],
        ] {
            manager.discovery = Some(thread::spawn(move || Ok(devices)));
            while !manager.discovery.as_ref().unwrap().is_finished() {
                thread::yield_now();
            }
            manager.tick().unwrap();
            assert_eq!(manager.owned.as_ref().unwrap().child.id(), id);
            assert!(manager.owned.as_ref().unwrap().stopping.is_none());
            assert_eq!(manager.snapshot().state, State::Refused);
        }
        manager.shutdown().unwrap();
        drop(manager);
        fs::remove_dir_all(dir).unwrap();
    }
}
