//! Exact-topology position persistence. Runtime display IDs never enter identity
//! keys. Missing/ambiguous identities and malformed stores fail closed.
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

const LIMIT: u64 = 1024 * 1024;
const HEADER: &str = "DOCKCAP-LAYOUT 1";
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("layout I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("layout format, identity, geometry or resource bound is invalid")]
    Invalid,
    #[error("layout changed on disk; retaining the newer file")]
    ConcurrentWrite,
    #[error("layout native operation failed: {0}")]
    Native(String),
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Identity(String);
impl Identity {
    /// Unknown serial remains distinct from a reported zero; UUID is required.
    pub fn native(
        uuid: &str,
        vendor: Option<u32>,
        model: Option<u32>,
        serial: Option<u32>,
    ) -> Result<Self, Error> {
        if uuid.is_empty() || uuid.len() > 256 {
            return Err(Error::Invalid);
        }
        Ok(Self(hash(
            format!("native:{uuid:?}:{vendor:?}:{model:?}:{serial:?}").as_bytes(),
        )))
    }
    /// The caller supplies validated physical EDID and stable USB identity,
    /// including a nonempty dock serial. Numeric registry IDs are never used.
    pub fn dock(edid: &[u8], connector: u8, stable_usb_identity: &str) -> Result<Self, Error> {
        if connector > 1 || stable_usb_identity.is_empty() || stable_usb_identity.len() > 4096 {
            return Err(Error::Invalid);
        }
        let edid = crate::displaylink::edid::Edid::parse(edid).map_err(|_| Error::Invalid)?;
        Ok(Self(hash(
            format!(
                "dock:{connector}:{stable_usb_identity:?}:{}",
                hash(edid.bytes())
            )
            .as_bytes(),
        )))
    }
}
fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub identity: Identity,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub entries: Vec<Entry>,
}
impl Profile {
    pub fn new(mut entries: Vec<Entry>) -> Result<Self, Error> {
        if entries.is_empty() || entries.len() > 16 {
            return Err(Error::Invalid);
        }
        entries.sort_by(|a, b| a.identity.cmp(&b.identity));
        if entries.windows(2).any(|p| p[0].identity == p[1].identity)
            || entries.iter().any(|e| e.width == 0 || e.height == 0)
        {
            return Err(Error::Invalid);
        }
        Ok(Self { entries })
    }
    fn key(&self) -> String {
        hash(
            self.entries
                .iter()
                .map(|e| format!("{} {} {}\n", e.identity.0, e.width, e.height))
                .collect::<String>()
                .as_bytes(),
        )
    }
}
#[derive(Default)]
pub struct Store {
    profiles: BTreeMap<String, Profile>,
    loaded: Option<Vec<u8>>,
}
impl Store {
    pub fn load(path: &Path) -> Result<Self, Error> {
        let bytes = read(path)?;
        let Some(bytes) = bytes else {
            return Ok(Self::default());
        };
        let source = std::str::from_utf8(&bytes).map_err(|_| Error::Invalid)?;
        let mut lines = source.lines();
        if lines.next() != Some(HEADER) {
            return Err(Error::Invalid);
        }
        let mut profiles = BTreeMap::new();
        while let Some(line) = lines.next() {
            let header = fields::<2>(line)?;
            if header[0] != "profile" {
                return Err(Error::Invalid);
            }
            let count = header[1].parse::<usize>().map_err(|_| Error::Invalid)?;
            if count == 0 || count > 16 || profiles.len() >= 32 {
                return Err(Error::Invalid);
            }
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                let fields = fields::<5>(lines.next().ok_or(Error::Invalid)?)?;
                if fields[0].len() != 64
                    || !fields[0]
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    return Err(Error::Invalid);
                }
                entries.push(Entry {
                    identity: Identity(fields[0].into()),
                    x: fields[1].parse().map_err(|_| Error::Invalid)?,
                    y: fields[2].parse().map_err(|_| Error::Invalid)?,
                    width: fields[3].parse().map_err(|_| Error::Invalid)?,
                    height: fields[4].parse().map_err(|_| Error::Invalid)?,
                });
            }
            let profile = Profile::new(entries)?;
            if profiles.insert(profile.key(), profile).is_some() {
                return Err(Error::Invalid);
            }
        }
        Ok(Self {
            profiles,
            loaded: Some(bytes),
        })
    }
    pub fn find(&self, current: &Profile) -> Option<&Profile> {
        self.profiles.get(&current.key())
    }
    /// Bootstrap inserts missing profiles only. Explicit later user movement may
    /// replace the exact topology, never another topology's profile.
    pub fn save(&mut self, path: &Path, profile: Profile, overwrite: bool) -> Result<bool, Error> {
        let key = profile.key();
        if let Some(existing) = self.profiles.get(&key) {
            if !overwrite || existing == &profile {
                return Ok(false);
            }
        } else if self.profiles.len() >= 32 {
            return Err(Error::Invalid);
        }
        if read(path)? != self.loaded {
            return Err(Error::ConcurrentWrite);
        }
        let mut next = self.profiles.clone();
        next.insert(key, profile);
        let mut encoded = format!("{HEADER}\n");
        for profile in next.values() {
            encoded.push_str(&format!("profile {}\n", profile.entries.len()));
            for e in &profile.entries {
                encoded.push_str(&format!(
                    "{} {} {} {} {}\n",
                    e.identity.0, e.x, e.y, e.width, e.height
                ));
            }
        }
        if encoded.len() as u64 > LIMIT {
            return Err(Error::Invalid);
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or(Error::Invalid)?;
        fs::create_dir_all(parent)?;
        let lock_path = append(path, ".lock");
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)?;
        let guard = Cleanup { path: lock_path };
        if read(path)? != self.loaded {
            return Err(Error::ConcurrentWrite);
        }
        let temp = append(path, &format!(".tmp.{}", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let temp_guard = Cleanup { path: temp.clone() };
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
        if let Some(previous) = &self.loaded {
            let backup = append(path, &format!(".backup.{}", hash(previous)));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&backup)
            {
                Ok(mut file) => {
                    file.write_all(previous)?;
                    file.sync_all()?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if read(&backup)?.as_deref() != Some(previous.as_slice()) {
                        return Err(Error::Invalid);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        fs::rename(&temp, path)?;
        fs::File::open(parent)?.sync_all()?;
        drop(temp_guard);
        drop(lock);
        drop(guard);
        self.profiles = next;
        self.loaded = Some(encoded.into_bytes());
        Ok(true)
    }
}
struct Cleanup {
    path: PathBuf,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
/// Parse fixed-width records without allocating proportional to hostile input.
fn fields<const N: usize>(line: &str) -> Result<[&str; N], Error> {
    let mut tokens = line.split_whitespace();
    let mut fields = [""; N];
    for field in &mut fields {
        *field = tokens.next().ok_or(Error::Invalid)?;
    }
    if tokens.next().is_some() {
        return Err(Error::Invalid);
    }
    Ok(fields)
}
fn append(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}
fn read(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if file.metadata()?.len() > LIMIT {
        return Err(Error::Invalid);
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(Error::Invalid);
    }
    Ok(Some(bytes))
}

#[cfg(target_os = "macos")]
pub mod native;

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(name: &str, x: i32) -> Entry {
        Entry {
            identity: Identity::native(name, Some(1), Some(2), None).unwrap(),
            x,
            y: -200,
            width: 1920,
            height: 1080,
        }
    }
    fn temporary() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir()
            .join(format!(
                "dockcap-layout-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ))
            .join("positions.v1")
    }
    #[test]
    fn exact_identity_geometry_profiles_reject_ambiguity_and_keep_negative_origins() {
        assert!(Identity::native("", None, None, None).is_err());
        let a = entry("uuid-a", -1920);
        let b = entry("uuid-b", 0);
        assert!(Profile::new(vec![a.clone(), a.clone()]).is_err());
        let p = Profile::new(vec![b.clone(), a.clone()]).unwrap();
        let mut moved = p.clone();
        moved.entries[0].x = 500;
        assert_eq!(p.key(), moved.key()); // Position is not identity.
        let mut resized = p.clone();
        resized.entries[0].width = 2560;
        assert_ne!(p.key(), resized.key());
        assert_ne!(
            Identity::native("uuid-a", Some(1), Some(2), None).unwrap(),
            Identity::native("uuid-a", Some(1), Some(2), Some(0)).unwrap()
        );
        let path = temporary();
        let mut store = Store::load(&path).unwrap();
        store.save(&path, p.clone(), false).unwrap();
        assert_eq!(Store::load(&path).unwrap().find(&p), Some(&p));
        assert_eq!(store.find(&Profile::new(vec![a]).unwrap()), None);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn atomic_replace_backups_bootstrap_and_other_topology_are_preserved() {
        let path = temporary();
        let first = Profile::new(vec![entry("a", -1920), entry("b", 0)]).unwrap();
        let mut store = Store::load(&path).unwrap();
        assert!(store.save(&path, first.clone(), false).unwrap());
        let original = std::fs::read(&path).unwrap();
        let mut moved = first.clone();
        moved.entries[0].x = -2560;
        assert!(!store.save(&path, moved.clone(), false).unwrap()); // Startup cannot overwrite known placement.
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(store.save(&path, moved.clone(), true).unwrap());
        assert_eq!(
            std::fs::read(append(&path, &format!(".backup.{}", hash(&original)))).unwrap(),
            original
        );
        let partial = Profile::new(vec![entry("a", 0)]).unwrap();
        store.save(&path, partial.clone(), false).unwrap();
        let read = Store::load(&path).unwrap();
        assert_eq!(read.find(&first), Some(&moved));
        assert_eq!(read.find(&partial), Some(&partial));
        assert!(!append(&path, ".lock").exists());
        assert!(!append(&path, &format!(".tmp.{}", std::process::id())).exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn corrupted_or_concurrently_changed_store_is_never_replaced() {
        let path = temporary();
        let p = Profile::new(vec![entry("a", 0)]).unwrap();
        let mut store = Store::load(&path).unwrap();
        store.save(&path, p.clone(), false).unwrap();
        for invalid in [
            "DOCKCAP-LAYOUT 2\n",
            "DOCKCAP-LAYOUT 1\nprofile 99999999\n",
            "DOCKCAP-LAYOUT 1\nprofile 1\nbad 0 0 100 100\n",
            "DOCKCAP-LAYOUT 1\nprofile 1\n",
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(Store::load(&path).is_err());
        }
        let mut moved = p;
        moved.entries[0].x = 200;
        assert!(matches!(
            store.save(&path, moved, true),
            Err(Error::ConcurrentWrite)
        ));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "DOCKCAP-LAYOUT 1\nprofile 1\n"
        );
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn dock_identity_is_edid_and_stable_metadata_not_runtime_display_ids() {
        let mut edid = vec![0; 128];
        edid[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        edid[127] = 0u8.wrapping_sub(edid.iter().fold(0u8, |a, b| a.wrapping_add(*b)));
        let first = Identity::dock(&edid, 1, "17e9:6013:unique-serial").unwrap();
        assert_eq!(
            first,
            Identity::dock(&edid, 1, "17e9:6013:unique-serial").unwrap()
        );
        assert_ne!(
            first,
            Identity::dock(&edid, 0, "17e9:6013:unique-serial").unwrap()
        );
        assert_ne!(
            first,
            Identity::dock(&edid, 1, "17e9:6013:other-serial").unwrap()
        );
        assert!(Identity::dock(&edid, 1, "").is_err());
        edid[30] ^= 1;
        assert!(Identity::dock(&edid, 1, "serial").is_err());
    }
}
