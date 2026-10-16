//! A simulated set of displays and capture sessions, for tests and demos without hardware.
//!
//! [`SimBackend`] implements the supervisor's [`Backend`] on top of a shared [`SimWorld`]
//! that tests mutate to model a dock being plugged, unplugged, put to sleep or mirrored.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use crate::error::CaptureError;
use crate::geometry::Rect;
use crate::supervisor::{Backend, Session, Target};
use crate::topology::{DisplayFilter, DisplayInfo};
use crate::DisplayId;

/// An external 3840x2160 display. `uuid: None` models a display the OS gave no UUID.
pub fn external(id: DisplayId, uuid: Option<&str>) -> DisplayInfo {
    DisplayInfo {
        id,
        uuid: uuid.map(str::to_string),
        bounds: Rect::new(0.0, 0.0, 1920.0, 1080.0),
        pixel_size: Some((3840, 2160)),
        refresh_hz: Some(60.0),
        rotation_degrees: 0.0,
        is_main: false,
        is_builtin: false,
        is_active: true,
        is_asleep: false,
        mirrors: None,
        vendor: Some(0x1c54),
        model: Some(0x2800),
        serial: None,
        unit: id,
    }
}

/// The built-in panel: 3024x1964 at 120 Hz.
pub fn builtin(id: DisplayId) -> DisplayInfo {
    DisplayInfo {
        bounds: Rect::new(0.0, 0.0, 1512.0, 982.0),
        pixel_size: Some((3024, 1964)),
        refresh_hz: Some(120.0),
        is_main: true,
        is_builtin: true,
        vendor: Some(0x610),
        model: Some(0xa05e),
        ..external(id, Some("builtin"))
    }
}

#[derive(Debug, Default)]
pub struct SimWorld {
    pub displays: Vec<DisplayInfo>,
    /// Number of upcoming start attempts that fail for a display (it is "not ready yet").
    pub start_failures: HashMap<DisplayId, usize>,
    /// Displays whose sessions refuse to stop.
    pub stop_fails: HashSet<DisplayId>,
    /// Sessions that exist right now. A leak shows up as a stale entry.
    pub live: HashSet<DisplayId>,
    /// "start <id>" and "stop <id>" in order.
    pub log: Vec<String>,
}

impl SimWorld {
    pub fn starts_of(&self, id: DisplayId) -> usize {
        self.log
            .iter()
            .filter(|l| **l == format!("start {id}"))
            .count()
    }
}

#[derive(Clone, Default)]
pub struct SimHandle(Rc<RefCell<SimWorld>>);

impl SimHandle {
    pub fn new(displays: Vec<DisplayInfo>) -> Self {
        Self(Rc::new(RefCell::new(SimWorld {
            displays,
            ..SimWorld::default()
        })))
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut SimWorld) -> R) -> R {
        f(&mut self.0.borrow_mut())
    }

    pub fn live(&self) -> Vec<DisplayId> {
        let mut v: Vec<_> = self.0.borrow().live.iter().copied().collect();
        v.sort_unstable();
        v
    }
}

pub struct SimBackend {
    world: SimHandle,
    filter: DisplayFilter,
}

impl SimBackend {
    pub fn new(world: SimHandle, filter: DisplayFilter) -> Self {
        Self { world, filter }
    }
}

impl SimBackend {
    pub fn set_filter(&mut self, filter: DisplayFilter) {
        self.filter = filter;
    }
}

pub struct SimSession {
    id: DisplayId,
    size: (usize, usize),
    world: SimHandle,
}

impl SimSession {
    /// Size the session was started with. For tests.
    pub fn size_for_test(&self) -> (usize, usize) {
        self.size
    }
}

impl Session for SimSession {
    fn display(&self) -> DisplayId {
        self.id
    }

    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn stop(self) -> Result<(), (Self, CaptureError)> {
        let refuses = self.world.with(|w| w.stop_fails.contains(&self.id));
        if refuses {
            return Err((self, CaptureError::StopTimeout(Duration::from_secs(5))));
        }
        let id = self.id;
        self.world.with(|w| w.log.push(format!("stop {id}")));
        Ok(())
    }
}

impl Drop for SimSession {
    fn drop(&mut self) {
        let id = self.id;
        self.world.with(|w| {
            w.live.remove(&id);
        });
    }
}

impl Backend for SimBackend {
    type Session = SimSession;

    fn targets(&mut self) -> Result<Vec<Target>, String> {
        Ok(self.world.with(|w| {
            w.displays
                .iter()
                .filter(|d| self.filter.admits(d))
                .map(|d| Target {
                    id: d.id,
                    pixel_size: d.pixel_size,
                })
                .collect()
        }))
    }

    fn start(&mut self, target: &Target) -> Result<SimSession, CaptureError> {
        let id = target.id;
        let size = target.pixel_size.unwrap_or((0, 0));
        let not_ready = self.world.with(|w| match w.start_failures.get_mut(&id) {
            Some(n) if *n > 0 => {
                *n -= 1;
                true
            }
            _ => false,
        });
        if not_ready {
            return Err(CaptureError::Start("display not ready".into()));
        }
        self.world.with(|w| {
            w.live.insert(id);
            w.log.push(format!("start {id}"));
        });
        Ok(SimSession {
            id,
            size,
            world: self.world.clone(),
        })
    }
}
