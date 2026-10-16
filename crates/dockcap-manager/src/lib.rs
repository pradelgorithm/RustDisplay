//! Bounded, explicitly owned driver supervision. This crate has no UI or AppKit.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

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
    #[default]
    Native4k60,
    Smooth1440p120,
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
    let target = dir.join("settings.json");
    let temporary = dir.join("settings.json.new");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(error)?;
    let result = (|| {
        file.write_all(&bytes).map_err(error)?;
        file.sync_all().map_err(error)?;
        match bounded_read(&target, 4096) {
            Ok(previous) if previous.len() <= 4096 => {
                let backup_new = dir.join("settings.json.bak.new");
                let mut backup = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&backup_new)
                    .map_err(error)?;
                let backup_result = (|| {
                    backup.write_all(&previous).map_err(error)?;
                    backup.sync_all().map_err(error)?;
                    fs::rename(&backup_new, dir.join("settings.json.bak")).map_err(error)?;
                    Ok(())
                })();
                if backup_result.is_err() {
                    let _ = fs::remove_file(backup_new);
                }
                backup_result?;
            }
            Ok(_) => return Err(error("Existing manager settings exceed4096bytes")),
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
    ready: bool,
    failed: bool,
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
                                    Lifecycle::Ready => {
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

pub struct Manager {
    instance: Option<File>,
    process_guard: Option<ProcessGuard>,
    cli_path: PathBuf,
    data_dir: PathBuf,
    log: Arc<Mutex<Log>>,
    log_path: PathBuf,
    enabled: bool,
    mode: PreferredMode,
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
        let log_path = data_dir.join("driver.log");
        let log = Arc::new(Mutex::new(Log::new(log_path.clone()).map_err(error)?));
        Ok(Self {
            instance: Some(instance),
            process_guard: Some(process_guard),
            cli_path,
            data_dir,
            log,
            log_path,
            enabled: false,
            mode: settings.preferred_mode,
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
        self.retry();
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
    pub fn retry(&mut self) {
        self.retry_at = Instant::now();
        self.failures = 0;
        self.last_discovery = None;
    }
    pub fn select_mode(&mut self, mode: PreferredMode) -> Result<()> {
        if self.mode != mode {
            save_settings(
                &self.data_dir,
                &Settings {
                    version: 1,
                    dock_serial: self.serial.clone(),
                    preferred_mode: mode,
                },
            )?;
            self.mode = mode;
            if let Some(owned) = self.owned.as_mut() {
                owned.request_stop(Instant::now())?;
            }
            self.retry();
        }
        Ok(())
    }
    pub fn is_quiescent(&self) -> bool {
        self.owned.is_none() && self.discovery.is_none()
    }
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            state: self.state.clone(),
            mode: self.mode,
            enabled: self.enabled,
            message: self.message.clone(),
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
                    self.owned = None;
                    self.backoff(
                        "Driver exited unsuccessfully; another driver may own the dock. See logs",
                        now,
                    );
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
        let (refresh, fps) = match self.mode {
            PreferredMode::Native4k60 => ("60", "60"),
            PreferredMode::Smooth1440p120 => ("120", "120"),
        };
        let child = Command::new(&self.cli_path)
            .args([
                "displaylink",
                "drive",
                &registry.to_string(),
                "1",
                "--seconds",
                "0",
                "--refresh",
                refresh,
                "--fps",
                fps,
                "--hidpi-width",
                "2304",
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
    fn directory() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "dockcap-manager-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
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
    fn settings_persist_mode_and_serial_and_fail_closed_with_original_bytes() {
        let _serial = MANAGER_TEST_LOCK.lock().unwrap();
        let dir = directory();
        let mut manager = Manager::new(PathBuf::from("unused"), dir.clone()).unwrap();
        manager.select_mode(PreferredMode::Smooth1440p120).unwrap();
        let original = fs::read(dir.join("settings.json")).unwrap();
        fs::create_dir(dir.join("settings.json.new")).unwrap();
        assert!(manager.select_mode(PreferredMode::Native4k60).is_err());
        assert_eq!(manager.mode, PreferredMode::Smooth1440p120);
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
        assert_eq!(manager.mode, PreferredMode::Smooth1440p120);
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
