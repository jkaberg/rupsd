//! `DeviceManager`: turns discovery events into start/stop intents and
//! decides device names. It spawns
//! nothing; workers run elsewhere. Keys and names are opaque strings.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rupsd_types::device::{DeviceKey, DiscoverEvent, Identity};
use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;
/// The name a lone UPS gets.
const SINGLE: &str = "ups";

#[derive(Debug, Serialize, Deserialize)]
struct Doc {
    v: u32,
    names: BTreeMap<String, String>,
}

/// Persistent physical key -> name map (`names.json`).
#[derive(Debug)]
pub struct NameStore {
    path: PathBuf,
    names: BTreeMap<String, String>,
    /// False after a load error: the file is left alone.
    writable: bool,
}

impl NameStore {
    /// Load `path`. A missing file is empty. A corrupt or unknown-version
    /// file gives an empty in-memory store that never writes, plus the
    /// error text.
    pub fn load(path: &Path) -> (Self, Option<String>) {
        let mut store = Self {
            path: path.to_owned(),
            names: BTreeMap::new(),
            writable: true,
        };
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (store, None),
            Err(e) => return store.failed(format!("cannot read {}: {e}", path.display())),
        };
        match serde_json::from_str::<Doc>(&text) {
            Ok(d) if d.v == VERSION => {
                store.names = d.names;
                (store, None)
            }
            Ok(d) => {
                let msg = format!("{}: unknown version {}", path.display(), d.v);
                store.failed(msg)
            }
            Err(e) => store.failed(format!("{}: {e}", path.display())),
        }
    }

    fn failed(mut self, msg: String) -> (Self, Option<String>) {
        self.writable = false;
        (self, Some(msg))
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.names.get(key).map(String::as_str)
    }

    fn key_of(&self, name: &str) -> Option<&str> {
        self.names
            .iter()
            .find(|(_, n)| n.as_str() == name)
            .map(|(k, _)| k.as_str())
    }

    /// Write atomically: temp file in the same directory, fsync, rename.
    fn save(&self) -> Result<(), String> {
        self.save_names(&self.names)
    }

    fn save_names(&self, names: &BTreeMap<String, String>) -> Result<(), String> {
        if !self.writable {
            return Ok(());
        }
        let doc = Doc {
            v: VERSION,
            names: names.clone(),
        };
        let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("json.tmp");
        let write = || -> std::io::Result<()> {
            let parent = self.path.parent().filter(|p| !p.as_os_str().is_empty());
            if let Some(p) = parent {
                fs::create_dir_all(p)?;
            }
            let mut f = fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, &self.path)?;
            // Make the rename itself durable.
            fs::File::open(parent.unwrap_or_else(|| Path::new(".")))?.sync_all()
        };
        write().map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("cannot write {}: {e}", self.path.display())
        })
    }

    /// Remove every entry named `name`; true if one existed.
    /// The names as they are now, for [`restore`](Self::restore).
    pub fn snapshot(&self) -> BTreeMap<String, String> {
        self.names.clone()
    }

    /// Put `snapshot` back (a forget whose caller gave up). Best effort on
    /// disk: a failed write is logged and memory still follows the file's
    /// intent.
    pub fn restore(&mut self, snapshot: BTreeMap<String, String>) {
        if let Err(e) = self.save_names(&snapshot) {
            tracing::error!(error = %e, "cannot restore names.json");
        }
        self.names = snapshot;
    }

    pub fn forget(&mut self, name: &str) -> Result<bool, String> {
        let mut next = self.names.clone();
        next.retain(|_, n| n != name);
        let removed = next.len() != self.names.len();
        if removed {
            // Memory changes only once the file is on disk.
            self.save_names(&next)?;
            self.names = next;
        }
        Ok(removed)
    }
}

/// What the manager asks its caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    Start { key: DeviceKey, instance: String },
    Stop { key: DeviceKey },
}

/// The name chosen for an identified device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assigned {
    pub name: String,
    pub warning: Option<String>,
}

/// Flatten a `devices.<name>.match` value, `{hid: {vid: 1754, port: "1-5"}}`,
/// to `{"hid.vid": "1754", "hid.port": "1-5"}`. Integers
/// become decimal strings (so YAML `0x06da` equals "1754"), strings stay.
pub fn flatten_match(v: &serde_json::Value) -> Result<BTreeMap<String, String>, String> {
    use serde_json::Value;
    let Value::Object(drivers) = v else {
        return Err("match must be a map keyed by driver".into());
    };
    let mut out = BTreeMap::new();
    for (driver, keys) in drivers {
        let Value::Object(keys) = keys else {
            return Err(format!("match.{driver} must be a map"));
        };
        for (k, v) in keys {
            let text = match v {
                Value::String(s) if k == "descriptor_sha256" => s.to_ascii_lowercase(),
                Value::String(s) => s.clone(),
                Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
                _ => return Err(format!("match.{driver}.{k} must be a string or an integer")),
            };
            out.insert(format!("{driver}.{k}"), text);
        }
    }
    Ok(out)
}

#[derive(Debug)]
pub struct DeviceManager {
    store: NameStore,
    /// `devices.<name>.match` pins: name -> keys that must all equal
    /// the device's matching keys.
    configured: BTreeMap<String, BTreeMap<String, String>>,
    present: BTreeSet<DeviceKey>,
}

impl DeviceManager {
    // config loader: `configured` must be built with `flatten_match` from
    // each `devices.<name>.match`; the YAML loader must call it.
    pub fn new(store: NameStore, configured: BTreeMap<String, BTreeMap<String, String>>) -> Self {
        Self {
            store,
            configured,
            present: BTreeSet::new(),
        }
    }

    pub fn on_event(&mut self, ev: DiscoverEvent) -> Vec<Intent> {
        match ev {
            DiscoverEvent::Added { key, instance } => {
                self.present.insert(key.clone());
                vec![Intent::Start { key, instance }]
            }
            DiscoverEvent::Removed { key, .. } => {
                self.present.remove(&key);
                vec![Intent::Stop { key }]
            }
        }
    }

    pub fn forget(&mut self, name: &str) -> Result<bool, String> {
        self.store.forget(name)
    }

    pub fn names_snapshot(&self) -> BTreeMap<String, String> {
        self.store.snapshot()
    }

    pub fn restore_names(&mut self, snapshot: BTreeMap<String, String>) {
        self.store.restore(snapshot);
    }

    /// Configured names plus the names of `names.json`: never cleared
    /// from an output (the MQTT adapter keeps their retained topics).
    pub fn known_names(&self) -> BTreeSet<String> {
        self.configured
            .keys()
            .cloned()
            .chain(self.store.names.values().cloned())
            .collect()
    }

    /// True when `name` is a `devices.<name>` entry of the config.
    pub fn is_configured(&self, name: &str) -> bool {
        self.configured.contains_key(name)
    }

    /// True when the name store holds `name`.
    pub fn knows(&self, name: &str) -> bool {
        self.store.key_of(name).is_some()
    }

    /// The configured name whose `match` fits `identity`. An empty
    /// `match` fits nothing.
    fn configured_for(&self, identity: &Identity) -> Option<&str> {
        self.configured
            .iter()
            .find(|(_, m)| {
                !m.is_empty()
                    && m.iter()
                        .all(|(k, v)| identity.matching_keys.get(k.as_str()) == Some(v))
            })
            .map(|(n, _)| n.as_str())
    }

    /// True when `name` is held by another key, in the store or config.
    fn taken(&self, name: &str, key: &str) -> bool {
        self.configured.contains_key(name) || self.store.key_of(name).is_some_and(|h| h != key)
    }

    /// The name for `identity`, its warning, whether it came from the
    /// store as it is, and whether it may take the name from another key.
    fn choose(&self, identity: &Identity) -> (String, Option<String>, bool, bool) {
        let key = identity.physical_key.0.as_str();
        if let Some(n) = self.configured_for(identity) {
            return (n.to_owned(), None, false, true);
        }
        if let Some(n) = self
            .store
            .get(key)
            .filter(|n| !self.configured.contains_key(*n))
        {
            return (n.to_owned(), None, true, true);
        }
        if self.may_take_single(&identity.physical_key) {
            return (SINGLE.to_owned(), None, false, true);
        }
        let base = identity.auto_name.to_string();
        let mut n = base.clone();
        let mut i = 2;
        while self.taken(&n, key) {
            n = format!("{base}_{i}");
            i += 1;
        }
        let w = format!("{key} has no name in the config; using {n}, please name it");
        (n, Some(w), false, false)
    }

    /// The name `identified` would give a device present alone, changing
    /// nothing and writing nothing (`rupsd dump`).
    pub fn peek_alone(&mut self, identity: &Identity) -> String {
        let present = std::mem::replace(
            &mut self.present,
            BTreeSet::from([identity.physical_key.clone()]),
        );
        let (name, ..) = self.choose(identity);
        self.present = present;
        name
    }

    /// Choose the name once the worker has the device's identity.
    pub fn identified(&mut self, identity: &Identity) -> Assigned {
        let key = identity.physical_key.0.as_str();
        let (name, mut warning, stored, takes_over) = self.choose(identity);
        if stored {
            return Assigned { name, warning };
        }
        if self.store.get(key) != Some(name.as_str()) {
            self.store
                .names
                .retain(|k, n| k != key && !(takes_over && *n == name));
            self.store.names.insert(key.to_owned(), name.clone());
            if let Err(e) = self.store.save() {
                warning = Some(warning.map_or(e.clone(), |w| format!("{w}; {e}")));
            }
        }
        Assigned { name, warning }
    }

    /// `ups` goes to the only device present when it is free, or held by
    /// a key that is absent (the cable moved) and not pinned by config.
    fn may_take_single(&self, key: &DeviceKey) -> bool {
        if self.present.len() != 1 || !self.present.contains(key) {
            return false;
        }
        if self.configured.contains_key(SINGLE) {
            return false;
        }
        self.store
            .key_of(SINGLE)
            .is_none_or(|holder| !self.present.contains(&DeviceKey(holder.to_owned())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("rupsd-mgr-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn file(&self) -> PathBuf {
            self.0.join("names.json")
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn id(key: &str, port: &str) -> Identity {
        Identity {
            physical_key: DeviceKey(key.into()),
            matching_keys: BTreeMap::from([(Arc::from("k"), key.to_owned())]),
            auto_name: Arc::from(format!("ups_{port}")),
        }
    }

    fn add(m: &mut DeviceManager, key: &str) {
        m.on_event(DiscoverEvent::Added {
            key: DeviceKey(key.into()),
            instance: "1".into(),
        });
    }

    fn mgr(d: &Dir, cfg: &[(&str, &str)]) -> DeviceManager {
        let (s, e) = NameStore::load(&d.file());
        assert_eq!(e, None);
        DeviceManager::new(
            s,
            cfg.iter()
                .map(|(k, n)| {
                    (
                        (*n).into(),
                        BTreeMap::from([("k".to_owned(), (*k).to_owned())]),
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn events_become_intents() {
        let d = Dir::new("intents");
        let mut m = mgr(&d, &[]);
        let k = DeviceKey("a".into());
        let v = m.on_event(DiscoverEvent::Added {
            key: k.clone(),
            instance: "3".into(),
        });
        assert_eq!(
            v,
            vec![Intent::Start {
                key: k.clone(),
                instance: "3".into()
            }]
        );
        let v = m.on_event(DiscoverEvent::Removed {
            key: k.clone(),
            instance: "3".into(),
        });
        assert_eq!(v, vec![Intent::Stop { key: k }]);
    }

    #[test]
    fn single_ups_is_ups_second_gets_slug_and_warning() {
        let d = Dir::new("second");
        let mut m = mgr(&d, &[]);
        add(&mut m, "A");
        assert_eq!(
            m.identified(&id("A", "1_5")),
            Assigned {
                name: "ups".into(),
                warning: None
            }
        );
        add(&mut m, "B");
        let b = m.identified(&id("B", "1_6"));
        assert_eq!(b.name, "ups_1_6");
        assert!(b.warning.is_some());
    }

    #[test]
    fn restart_keeps_both_names() {
        let d = Dir::new("restart");
        let mut m = mgr(&d, &[]);
        add(&mut m, "A");
        m.identified(&id("A", "1_5"));
        add(&mut m, "B");
        m.identified(&id("B", "1_6"));
        let mut m = mgr(&d, &[]);
        add(&mut m, "B");
        add(&mut m, "A");
        assert_eq!(m.identified(&id("B", "1_6")).name, "ups_1_6");
        assert_eq!(m.identified(&id("A", "1_5")).name, "ups");
    }

    #[test]
    fn cable_moved_with_one_ups_keeps_ups() {
        let d = Dir::new("moved");
        let mut m = mgr(&d, &[]);
        add(&mut m, "A");
        m.identified(&id("A", "1_5"));
        m.on_event(DiscoverEvent::Removed {
            key: DeviceKey("A".into()),
            instance: "1".into(),
        });
        add(&mut m, "B");
        assert_eq!(m.identified(&id("B", "1_6")).name, "ups");
        // The entry moved: A is no longer stored.
        assert_eq!(m.store.get("A"), None);
    }

    #[test]
    fn port_change_with_two_devices_does_not_move_ups() {
        let d = Dir::new("two");
        let mut m = mgr(&d, &[]);
        add(&mut m, "A");
        m.identified(&id("A", "1_5"));
        add(&mut m, "B");
        m.identified(&id("B", "1_6"));
        // A moves to port C while B stays.
        m.on_event(DiscoverEvent::Removed {
            key: DeviceKey("A".into()),
            instance: "1".into(),
        });
        add(&mut m, "C");
        let c = m.identified(&id("C", "1_7"));
        assert_eq!(c.name, "ups_1_7");
        assert_eq!(m.store.get("A"), Some("ups"));
    }

    #[test]
    fn configured_name_wins_and_is_persisted() {
        let d = Dir::new("cfg");
        let mut m = mgr(&d, &[("A", "rack")]);
        add(&mut m, "A");
        assert_eq!(
            m.identified(&id("A", "1_5")),
            Assigned {
                name: "rack".into(),
                warning: None
            }
        );
        let m = mgr(&d, &[]);
        assert_eq!(m.store.get("A"), Some("rack"));
    }

    #[test]
    fn configured_name_overrides_stored_one() {
        let d = Dir::new("override");
        let mut m = mgr(&d, &[]);
        add(&mut m, "A");
        m.identified(&id("A", "1_5"));
        let mut m = mgr(&d, &[("A", "rack")]);
        add(&mut m, "A");
        assert_eq!(m.identified(&id("A", "1_5")).name, "rack");
        assert_eq!(m.store.get("A"), Some("rack"));
    }

    #[test]
    fn write_is_atomic_and_leaves_no_temp_file() {
        let d = Dir::new("atomic");
        let mut m = mgr(&d, &[]);
        add(&mut m, "A");
        m.identified(&id("A", "1_5"));
        let files: Vec<_> = fs::read_dir(&d.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files, vec![std::ffi::OsString::from("names.json")]);
        let text = fs::read_to_string(d.file()).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({"v": 1, "names": {"A": "ups"}})
        );
    }

    #[test]
    fn forget_removes_the_entry() {
        let d = Dir::new("forget");
        let mut m = mgr(&d, &[]);
        add(&mut m, "A");
        m.identified(&id("A", "1_5"));
        assert_eq!(m.forget("ups"), Ok(true));
        assert_eq!(m.forget("ups"), Ok(false));
        assert_eq!(mgr(&d, &[]).store.get("A"), None);
    }

    #[test]
    fn unknown_version_and_corrupt_files_run_in_memory_and_stay_untouched() {
        for (tag, body) in [("version", r#"{"v":2,"names":{}}"#), ("corrupt", "{nope")] {
            let d = Dir::new(tag);
            fs::write(d.file(), body).unwrap();
            let (s, e) = NameStore::load(&d.file());
            assert!(e.is_some());
            let mut m = DeviceManager::new(s, BTreeMap::new());
            add(&mut m, "A");
            assert_eq!(m.identified(&id("A", "1_5")).name, "ups");
            assert_eq!(fs::read_to_string(d.file()).unwrap(), body);
        }
    }

    #[test]
    fn auto_name_does_not_steal_another_keys_name() {
        let d = Dir::new("steal");
        let mut m = mgr(&d, &[]);
        // Same port, different VID:PID: the same slug.
        add(&mut m, "A");
        m.identified(&id("A", "1_5"));
        add(&mut m, "B");
        assert_eq!(m.identified(&id("B", "1_5")).name, "ups_1_5");
        add(&mut m, "C");
        assert_eq!(m.identified(&id("C", "1_5")).name, "ups_1_5_2");
        assert_eq!(m.store.get("B"), Some("ups_1_5"));
        assert_eq!(m.store.get("C"), Some("ups_1_5_2"));
        assert_eq!(m.store.get("A"), Some("ups"));
    }

    #[test]
    fn stored_name_given_to_another_key_by_config_is_skipped() {
        let d = Dir::new("skip");
        let mut m = mgr(&d, &[]);
        add(&mut m, "A");
        m.identified(&id("A", "1_5"));
        let mut m = mgr(&d, &[("B", "ups")]);
        add(&mut m, "A");
        add(&mut m, "B");
        let a = m.identified(&id("A", "1_5"));
        assert_eq!(a.name, "ups_1_5");
        assert_eq!(m.identified(&id("B", "1_6")).name, "ups");
    }

    #[test]
    fn config_match_picks_the_right_device() {
        let d = Dir::new("match");
        let (s, _) = NameStore::load(&d.file());
        let pin = BTreeMap::from([("port".to_owned(), "1-6".to_owned())]);
        let mut m = DeviceManager::new(s, BTreeMap::from([("rack".to_owned(), pin)]));
        add(&mut m, "A");
        add(&mut m, "B");
        let with_port = |key: &str, port: &str| {
            let mut i = id(key, port);
            i.matching_keys.insert(Arc::from("port"), port.to_owned());
            i
        };
        assert_eq!(m.identified(&with_port("A", "1-5")).name, "ups_1-5");
        assert_eq!(m.identified(&with_port("B", "1-6")).name, "rack");
    }

    #[test]
    fn match_flattens_to_driver_dotted_keys_with_decimal_integers() {
        let v = serde_json::json!({"hid": {"vid": 1754, "port": "1-5", "product": "PPC"}});
        let m = flatten_match(&v).unwrap();
        assert_eq!(m["hid.vid"], "1754");
        assert_eq!(m["hid.port"], "1-5");
        assert_eq!(m["hid.product"], "PPC");
        assert_eq!(m.len(), 3);
        assert!(flatten_match(&serde_json::json!({"hid": {"vid": 1.5}})).is_err());
        assert!(flatten_match(&serde_json::json!("x")).is_err());
    }

    #[test]
    fn descriptor_sha256_is_lowercased() {
        let v = serde_json::json!({"hid": {"descriptor_sha256": "ABCdef01"}});
        assert_eq!(
            flatten_match(&v).unwrap()["hid.descriptor_sha256"],
            "abcdef01"
        );
    }

    #[test]
    fn save_creates_the_parent_directory() {
        let d = Dir::new("mkdir");
        let (s, _) = NameStore::load(&d.0.join("sub/dir/names.json"));
        let mut m = DeviceManager::new(s, BTreeMap::new());
        add(&mut m, "A");
        assert_eq!(m.identified(&id("A", "1_5")).warning, None);
        assert!(d.0.join("sub/dir/names.json").exists());
    }
}
