//! Who is logged in to which ups.
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use tokio::sync::watch;

/// How many clients are logged in and how many of them have read a
/// status containing `FSD` since the commit. Host sync waits on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FsdCounts {
    pub logged_in: usize,
    pub read: usize,
}

#[derive(Debug)]
pub struct Logins {
    by_ups: Mutex<BTreeMap<String, Vec<(u64, IpAddr)>>>,
    /// Connection ids that read `FSD`; only logged-in ones are counted.
    fsd_read: Mutex<BTreeSet<u64>>,
    /// Bumped on every login, logout and `FSD` read: host sync waits on it.
    changed: watch::Sender<u64>,
}

impl Default for Logins {
    fn default() -> Logins {
        Logins {
            by_ups: Mutex::default(),
            fsd_read: Mutex::default(),
            changed: watch::channel(0).0,
        }
    }
}

impl Logins {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Vec<(u64, IpAddr)>>> {
        self.by_ups.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn add(&self, ups: &str, id: u64, ip: IpAddr) {
        self.lock()
            .entry(ups.to_owned())
            .or_default()
            .push((id, ip));
        self.bump();
    }

    fn bump(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Changes on every login, logout and `FSD` read.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// The connections logged in now (to any ups).
    pub fn logged_in(&self) -> BTreeSet<u64> {
        self.lock().values().flatten().map(|(i, _)| *i).collect()
    }

    /// Of `ids`, how many have read `FSD` or are no longer logged in.
    pub fn seen(&self, ids: &BTreeSet<u64>) -> usize {
        let now = self.logged_in();
        let read = self.fsd_read.lock().unwrap_or_else(PoisonError::into_inner);
        ids.iter()
            .filter(|i| !now.contains(i) || read.contains(i))
            .count()
    }

    /// Note that connection `id` was told a status with `FSD` in it.
    pub fn mark_fsd(&self, id: u64) {
        self.fsd_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id);
        self.bump();
    }

    /// Logged-in clients, and those of them that have read `FSD`.
    pub fn fsd_counts(&self) -> FsdCounts {
        let g = self.lock();
        let read = self.fsd_read.lock().unwrap_or_else(PoisonError::into_inner);
        let ids = g.values().flatten().map(|(i, _)| *i);
        FsdCounts {
            logged_in: ids.clone().count(),
            read: ids.filter(|i| read.contains(i)).count(),
        }
    }

    /// Drop a connection's login, if it has one.
    pub fn remove(&self, id: u64) {
        self.fsd_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        let mut g = self.lock();
        for v in g.values_mut() {
            v.retain(|(i, _)| *i != id);
        }
        g.retain(|_, v| !v.is_empty());
        drop(g);
        self.bump();
    }

    pub fn count(&self, ups: &str) -> usize {
        self.lock().get(ups).map_or(0, Vec::len)
    }

    pub fn list(&self, ups: &str) -> Vec<IpAddr> {
        self.lock()
            .get(ups)
            .map_or_else(Vec::new, |v| v.iter().map(|(_, ip)| *ip).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_count_remove() {
        let l = Logins::default();
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        l.add("a", 1, ip);
        l.add("a", 2, ip);
        l.add("b", 3, ip);
        assert_eq!((l.count("a"), l.count("b"), l.count("c")), (2, 1, 0));
        l.remove(1);
        l.remove(9);
        assert_eq!(l.count("a"), 1);
        assert_eq!(l.list("a"), [ip]);
    }
}
