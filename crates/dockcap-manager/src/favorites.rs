//! Explicit presets live outside the automatic layout tracker.
use super::{bounded_read, error, replace_json, Manager, PreferredMode, Result, State};
use dockcap::displaylink::scaling::Scale;
use dockcap::layout::native::{Binding, Desktop, FavoriteLayout};
use std::{io, path::Path};

const LIMIT: u64 = 16 * 1024;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    A,
    B,
}
impl Slot {
    fn filename(self) -> &'static str {
        match self {
            Self::A => "favorite-a.json",
            Self::B => "favorite-b.json",
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Favorite {
    version: u8,
    layout: FavoriteLayout,
    mode: Option<PreferredMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scale: Option<Scale>,
}

impl Favorite {
    fn load(dir: &Path, slot: Slot) -> Result<Option<Self>> {
        let bytes = match bounded_read(&dir.join(slot.filename()), LIMIT) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other.map_err(error)?,
        };
        if bytes.len() as u64 > LIMIT {
            return Err(error("Favorite too large"));
        }
        let favorite: Self = serde_json::from_slice(&bytes).map_err(error)?;
        if favorite.version != 1 {
            return Err(error("Unknown favorite version"));
        }
        if favorite.mode.is_none() && favorite.scale.is_some() {
            return Err(error("Native favorites cannot set a dock desktop size"));
        }
        Ok(Some(favorite))
    }
}

impl Manager {
    fn layout_binding(&self) -> Result<Option<Binding>> {
        if self.owned.is_none()
            && matches!(
                self.state,
                State::Stopped | State::WaitingForDock | State::Discovering
            )
        {
            return Ok(None);
        }
        let (id, layout) = self
            .active_layout()
            .ok_or_else(|| error("Wait for the current display to finish connecting"))?;
        Ok(Some(Binding {
            id,
            serial: layout.serial,
            identity: layout.identity,
        }))
    }

    pub fn arrange_row(&self, reverse: bool) -> Result<()> {
        let binding = self.layout_binding()?;
        Desktop::read(binding.as_ref())
            .and_then(|d| d.arrange_row(reverse))
            .map_err(error)
    }

    pub fn save_favorite(&self, slot: Slot) -> Result<()> {
        let binding = self.layout_binding()?;
        let layout = Desktop::read(binding.as_ref())
            .and_then(|d| d.favorite())
            .map_err(error)?;
        let favorite = Favorite {
            version: 1,
            layout,
            scale: binding
                .as_ref()
                .and_then(|b| self.sizes.get(&b.identity).copied()),
            mode: binding.map(|_| self.mode),
        };
        // Preserve corrupt or newer settings instead of silently overwriting them.
        Favorite::load(&self.data_dir, slot)?;
        replace_json(
            &self.data_dir,
            slot.filename(),
            &serde_json::to_vec(&favorite).map_err(error)?,
            LIMIT,
        )
    }

    pub fn has_favorite(&self, slot: Slot) -> bool {
        self.data_dir.join(slot.filename()).is_file()
    }

    /// Only an explicit restore may switch mode. The caller holds a one-shot
    /// pending restore until a replacement driver supplies fresh identity.
    pub fn restore_favorite(&mut self, slot: Slot) -> Result<Option<Favorite>> {
        let favorite = Favorite::load(&self.data_dir, slot)?
            .ok_or_else(|| error("Save this favorite first"))?;
        let binding = self.layout_binding()?;
        if binding.is_some() != favorite.mode.is_some() {
            return Err(error("Favorite belongs to a different display driver"));
        }
        let current = Desktop::read(binding.as_ref()).map_err(error)?;
        if let (Some(mode), Some(binding)) = (favorite.mode, binding.as_ref()) {
            let scale = favorite.scale.unwrap_or_default();
            if self.mode != mode
                || self
                    .sizes
                    .get(&binding.identity)
                    .copied()
                    .unwrap_or_default()
                    != scale
            {
                // Smooth can change the virtual screen's logical geometry.
                // Check all other screens now, then the full layout after restart.
                current
                    .validate_mode_switch(&favorite.layout)
                    .map_err(error)?;
                self.select_preferences(mode, Some((&binding.identity, scale)))?;
                return Ok(Some(favorite));
            }
        }
        current.apply(&favorite.layout).map_err(error)?;
        Ok(None)
    }

    pub fn finish_favorite(&self, favorite: &Favorite) -> Result<bool> {
        if !self.enabled || Some(self.mode) != favorite.mode {
            return Err(error("Display mode changed. Favorite canceled"));
        }
        if self.state != State::Running {
            return Ok(false);
        }
        let Some(binding) = self.layout_binding().ok().flatten() else {
            return Ok(false);
        };
        if self
            .sizes
            .get(&binding.identity)
            .copied()
            .unwrap_or_default()
            != favorite.scale.unwrap_or_default()
        {
            return Err(error("Desktop size changed. Favorite canceled"));
        }
        Desktop::read(Some(&binding))
            .and_then(|d| d.apply(&favorite.layout))
            .map_err(error)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_managed_favorites_default_to_automatic_and_new_sizes_roundtrip() {
        let dir = crate::tests::directory();
        let path = dir.join(Slot::A.filename());
        let legacy = serde_json::json!({"version":1,"mode":"Native4k60","layout":{"profile":{"entries":[]},"rates":{}}});
        std::fs::write(&path, legacy.to_string()).unwrap();
        let mut favorite = Favorite::load(&dir, Slot::A).unwrap().unwrap();
        assert_eq!(favorite.scale.unwrap_or_default(), Scale::Automatic);
        favorite.scale = Some(Scale::Points1440);
        std::fs::write(&path, serde_json::to_vec(&favorite).unwrap()).unwrap();
        assert_eq!(
            Favorite::load(&dir, Slot::A).unwrap().unwrap().scale,
            Some(Scale::Points1440)
        );
        favorite.mode = None;
        std::fs::write(&path, serde_json::to_vec(&favorite).unwrap()).unwrap();
        assert!(Favorite::load(&dir, Slot::A).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
