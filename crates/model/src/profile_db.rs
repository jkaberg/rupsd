//! Profile database: loading, `extends` chains and driver-agnostic matching
//! dispatch.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::profile::{CommandMapping, EffectiveHost, Profile};

/// A load error or warning with the source it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadIssue {
    pub source: String,
    pub message: String,
}

/// `extends` chain failure for one profile.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChainError {
    #[error("unknown profile {0}")]
    Unknown(String),
    #[error("profile {id} extends missing parent {parent}")]
    MissingParent { id: String, parent: String },
    #[error("extends cycle at {0}")]
    Cycle(String),
}

/// Where a profile came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Embedded,
    ProfilesD,
}

/// A driver's check of one profile's `<driver>:` block.
pub type DataCheck = fn(&Value) -> Result<(), String>;

/// What the database needs to know about a registered driver (driver-agnostic).
#[derive(Debug, Clone)]
pub struct DriverSpec {
    pub driver: String,
    /// The driver's generic profile id (implicit chain bottom).
    pub generic_profile: String,
    keys: Vec<String>,
    /// Checks a profile's own `<driver>:` block at load (opaque to the
    /// core); an error makes the profile a load error.
    check_data: Option<DataCheck>,
}

impl DriverSpec {
    /// `keys` are the driver-scoped setting and `pre_match` keys, each
    /// `<driver>.…`; a trailing `.*` matches any key below that prefix.
    pub fn new(driver: &str, generic_profile: &str, keys: &[&str]) -> DriverSpec {
        DriverSpec {
            driver: driver.into(),
            generic_profile: generic_profile.into(),
            keys: keys.iter().map(|k| (*k).into()).collect(),
            check_data: None,
        }
    }

    /// Check each profile's `<driver>:` block with `check` at load.
    #[must_use]
    pub fn with_data_check(mut self, check: DataCheck) -> DriverSpec {
        self.check_data = Some(check);
        self
    }

    /// Whether the driver declares `key`. Only keys under `<driver>.` qualify.
    pub fn declares_key(&self, key: &str) -> bool {
        key.strip_prefix(self.driver.as_str())
            .is_some_and(|r| r.starts_with('.'))
            && self.keys.iter().any(|k| match k.strip_suffix(".*") {
                Some(prefix) => key.starts_with(prefix) && key[prefix.len()..].starts_with('.'),
                None => k == key,
            })
    }
}

/// Generic keys the core declares.
fn core_declares_key(key: &str) -> bool {
    const EXACT: &[&str] = &[
        "lifecycle.reopen_after_failures",
        "poll.interval",
        "poll.on_battery_interval",
        "poll.full_every",
        "poll.cycle_budget",
    ];
    const PREFIXES: &[&str] = &[
        "status.",
        "identity.",
        "policy.",
        "variables.",
        "capabilities.",
        "commands.",
    ];
    EXACT.contains(&key) || PREFIXES.iter().any(|p| key.starts_with(p))
}

#[derive(Debug)]
struct Entry {
    profile: Profile,
    origin: Origin,
    source: String,
}

/// All loaded profiles.
#[derive(Debug, Default)]
pub struct ProfileDb {
    entries: BTreeMap<String, Entry>,
    /// driver id -> generic profile id
    generics: BTreeMap<String, String>,
    /// ids that loaded but whose `extends` chain is broken (excluded)
    broken: BTreeSet<String>,
    errors: Vec<LoadIssue>,
    warnings: Vec<LoadIssue>,
}

impl ProfileDb {
    /// Build from `(origin, source label, text)` triples. A bad profile
    /// (syntax, unregistered driver, undeclared key, broken `extends` chain)
    /// is recorded in [`errors`](Self::errors) and excluded from matching,
    /// pinning and `pre_match`. Duplicate ids resolve independent of order.
    pub fn new(drivers: &[DriverSpec], sources: &[(Origin, &str, &str)]) -> ProfileDb {
        let mut db = ProfileDb::default();
        for d in drivers {
            db.generics
                .insert(d.driver.clone(), d.generic_profile.clone());
        }
        for (origin, source, text) in sources {
            let err = |db: &mut ProfileDb, message: String| {
                db.errors.push(LoadIssue {
                    source: (*source).into(),
                    message,
                });
            };
            let mut profile = match Profile::from_yaml(text) {
                Ok(p) => p,
                Err(e) => {
                    err(&mut db, e.to_string());
                    continue;
                }
            };
            if let Err(e) = crate::variables::normalise_enum_literals(
                &format!("profile {}", profile.id),
                &mut profile.variables,
                crate::registry::Registry::builtin(),
            ) {
                err(&mut db, e.to_string());
                continue;
            }
            let Some(spec) = drivers.iter().find(|d| d.driver == profile.driver) else {
                err(&mut db, format!("unknown driver {}", profile.driver));
                continue;
            };
            let bad = profile
                .pre_match
                .keys()
                .chain(profile.settings.keys())
                .find(|k| !core_declares_key(k) && !spec.declares_key(k));
            if let Some(k) = bad {
                err(
                    &mut db,
                    format!("key {k} is not declared by driver {}", spec.driver),
                );
                continue;
            }
            if let (Some(check), Some(data)) = (spec.check_data, &profile.driver_data)
                && let Err(e) = check(data)
            {
                err(
                    &mut db,
                    format!("profile {}: {}.{e}", profile.id, spec.driver),
                );
                continue;
            }
            db.insert(*origin, source, profile);
        }
        db.resolve_chains();
        db
    }

    fn insert(&mut self, origin: Origin, source: &str, profile: Profile) {
        if let Some(old) = self.entries.get(&profile.id) {
            let (nv, ov) = (profile.profile_version, old.profile.profile_version);
            // profiles.d replaces embedded only with a higher version; the
            // same origin: higher wins, equal keeps the first.
            let keep_new = match (origin, old.origin) {
                // profiles.d (old) stays unless the embedded one is at least as new
                (Origin::Embedded, Origin::ProfilesD) => nv >= ov,
                _ => nv > ov,
            };
            self.warnings.push(LoadIssue {
                source: source.into(),
                message: format!(
                    "profile id {} also defined in {} (versions {} and {}): {} wins",
                    profile.id,
                    old.source,
                    ov,
                    nv,
                    if keep_new { "this one" } else { "the other" }
                ),
            });
            if !keep_new {
                return;
            }
        }
        self.entries.insert(
            profile.id.clone(),
            Entry {
                profile,
                origin,
                source: source.into(),
            },
        );
    }

    /// Check every `extends` chain once; broken profiles (and everything
    /// extending them) are recorded and removed from `entries`.
    fn resolve_chains(&mut self) {
        let mut broken: Vec<(String, String, String)> = Vec::new();
        for (id, e) in &self.entries {
            if let Some(msg) = self.chain_problem(&e.profile) {
                broken.push((id.clone(), e.source.clone(), msg));
            }
        }
        for (id, source, message) in broken {
            self.errors.push(LoadIssue { source, message });
            self.entries.remove(&id);
            self.broken.insert(id);
        }
    }

    fn chain_problem(&self, start: &Profile) -> Option<String> {
        let mut seen = BTreeSet::new();
        let mut cur = start;
        loop {
            if !seen.insert(cur.id.as_str()) {
                return Some(ChainError::Cycle(cur.id.clone()).to_string());
            }
            let Some(parent) = &cur.extends else {
                return None;
            };
            let Some(p) = self.entries.get(parent) else {
                return Some(
                    ChainError::MissingParent {
                        id: cur.id.clone(),
                        parent: parent.clone(),
                    }
                    .to_string(),
                );
            };
            if p.profile.driver != start.driver {
                return Some(format!(
                    "profile {} (driver {}) extends {} of driver {}",
                    cur.id, start.driver, parent, p.profile.driver
                ));
            }
            cur = &p.profile;
        }
    }

    /// The generic profile id of a registered driver.
    pub fn generic_for(&self, driver: &str) -> Option<&str> {
        self.generics.get(driver).map(String::as_str)
    }

    pub fn profile(&self, id: &str) -> Option<&Profile> {
        self.entries.get(id).map(|e| &e.profile)
    }

    /// Every loaded profile, ordered by id.
    pub fn profiles(&self) -> impl Iterator<Item = &Profile> {
        self.entries.values().map(|e| &e.profile)
    }

    /// Whether `id` loaded but was excluded for a broken `extends` chain.
    pub fn is_broken(&self, id: &str) -> bool {
        self.broken.contains(id)
    }

    /// Load errors: syntax, driver, keys and broken chains.
    pub fn errors(&self) -> &[LoadIssue] {
        &self.errors
    }

    pub fn warnings(&self) -> &[LoadIssue] {
        &self.warnings
    }

    /// The `extends` chain of `id`, root first, with the driver's generic
    /// profile implicitly at the bottom.
    pub fn chain(&self, id: &str) -> Result<Vec<&Profile>, ChainError> {
        let mut out: Vec<&Profile> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cur = self
            .profile(id)
            .ok_or_else(|| ChainError::Unknown(id.into()))?;
        loop {
            if !seen.insert(cur.id.as_str()) {
                return Err(ChainError::Cycle(cur.id.clone()));
            }
            out.push(cur);
            match &cur.extends {
                None => break,
                Some(parent) => {
                    cur = self
                        .profile(parent)
                        .ok_or_else(|| ChainError::MissingParent {
                            id: cur.id.clone(),
                            parent: parent.clone(),
                        })?;
                }
            }
        }
        let driver = &out[0].driver;
        if let Some(g) = self.generics.get(driver)
            && !seen.contains(g.as_str())
        {
            {
                let gp = self.profile(g).ok_or_else(|| ChainError::MissingParent {
                    id: id.into(),
                    parent: g.clone(),
                })?;
                out.push(gp);
            }
        }
        out.reverse();
        Ok(out)
    }

    /// Effective `pre_match` of `id`: own plus inherited, children override.
    pub fn effective_pre_match(&self, id: &str) -> Result<BTreeMap<String, Value>, ChainError> {
        let mut m = BTreeMap::new();
        for p in self.chain(id)? {
            for (k, v) in &p.pre_match {
                m.insert(k.clone(), v.value.clone());
            }
        }
        Ok(m)
    }

    /// Effective command mappings of `id`: own plus inherited, children
    /// override by name or drop one with `remove: true`; sorted by name.
    pub fn effective_commands(&self, id: &str) -> Result<Vec<CommandMapping>, ChainError> {
        let mut m: BTreeMap<String, CommandMapping> = BTreeMap::new();
        for p in self.chain(id)? {
            for c in p.command_mappings() {
                m.insert(c.name.clone(), c);
            }
            for name in p.removed_commands() {
                m.remove(&name);
            }
        }
        Ok(m.into_values().collect())
    }

    /// Effective host setup of `id`: own plus inherited, children override.
    pub fn effective_host(&self, id: &str) -> Result<EffectiveHost, ChainError> {
        let mut h = EffectiveHost::default();
        for p in self.chain(id)? {
            if let Some(e) = &p.host.kernel_driver {
                h.kernel_driver = Some(e.value);
            }
            if let Some(e) = &p.host.autosuspend {
                h.autosuspend = Some(e.value);
            }
        }
        Ok(h)
    }
}

/// Per-device matching rules supplied by a driver.
pub trait ProfileMatcher {
    fn driver(&self) -> &str;
    /// `None` = no match; `Some(tuple)` = match, compared lexicographically.
    fn specificity(&self, match_block: &Value) -> Result<Option<Vec<u32>>, String>;
    /// Whether the profile's effective `pre_match` applies before full matching.
    fn pre_match_applies(&self, match_block: &Value) -> bool;
}

/// How a profile was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    Pinned,
    Matched,
    Generic,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SelectionError {
    #[error("profiles {a} and {b} tie")]
    Tie { a: String, b: String },
    #[error("pinned profile {0} does not exist")]
    PinnedUnknown(String),
    #[error("pinned profile {0} is abstract")]
    PinnedAbstract(String),
    #[error("pinned profile {0} has a broken extends chain")]
    PinnedBroken(String),
    #[error("driver {0} is not registered")]
    UnknownDriver(String),
    #[error("pinned profile {id} belongs to driver {driver}")]
    PinnedWrongDriver { id: String, driver: String },
    #[error("profile {id} has a bad match block: {message}")]
    BadMatch { id: String, message: String },
}

/// Result of [`select`].
#[derive(Debug)]
pub struct Selection<'a> {
    /// `None` only when the generic profile is not in the database.
    pub profile: Option<&'a Profile>,
    pub how: How,
    pub error: Option<SelectionError>,
}

/// Choose the profile for one device.
pub fn select<'a>(
    db: &'a ProfileDb,
    matcher: &dyn ProfileMatcher,
    pinned: Option<&str>,
) -> Selection<'a> {
    let generic = |error| Selection {
        profile: db.generic_for(matcher.driver()).and_then(|g| db.profile(g)),
        how: How::Generic,
        error,
    };
    if db.generic_for(matcher.driver()).is_none() {
        return generic(Some(SelectionError::UnknownDriver(matcher.driver().into())));
    }
    if let Some(id) = pinned {
        if db.is_broken(id) {
            return generic(Some(SelectionError::PinnedBroken(id.into())));
        }
        return match db.profile(id) {
            None => generic(Some(SelectionError::PinnedUnknown(id.into()))),
            Some(p) if p.driver != matcher.driver() => {
                generic(Some(SelectionError::PinnedWrongDriver {
                    id: id.into(),
                    driver: p.driver.clone(),
                }))
            }
            Some(p) if p.is_abstract => generic(Some(SelectionError::PinnedAbstract(id.into()))),
            Some(p) => Selection {
                profile: Some(p),
                how: How::Pinned,
                error: None,
            },
        };
    }
    let mut error = None;
    let mut scored: Vec<(Vec<u32>, &Profile)> = Vec::new();
    for p in db
        .profiles()
        .filter(|p| !p.is_abstract && p.driver == matcher.driver())
    {
        let Some(block) = p.own_match() else { continue };
        match matcher.specificity(block) {
            Ok(Some(t)) => scored.push((t, p)),
            Ok(None) => {}
            Err(message) => {
                error.get_or_insert(SelectionError::BadMatch {
                    id: p.id.clone(),
                    message,
                });
            }
        }
    }
    scored.sort_by(|x, y| y.0.cmp(&x.0));
    match scored.as_slice() {
        [] => generic(error),
        [(t0, a), (t1, b), ..] if t0 == t1 => generic(Some(SelectionError::Tie {
            a: a.id.clone(),
            b: b.id.clone(),
        })),
        [(_, a), ..] => Selection {
            profile: Some(a),
            how: How::Matched,
            error,
        },
    }
}

/// `(profile id, key, value)` from every non-abstract profile of the driver
/// whose match passes `pre_match_applies`, using its effective `pre_match`.
/// The driver's generic profile never contributes on its own (built-in
/// defaults cover the generic case); its `pre_match` is still inherited.
pub fn pre_match_contributions(
    db: &ProfileDb,
    matcher: &dyn ProfileMatcher,
) -> Vec<(String, String, Value)> {
    let mut out = Vec::new();
    let generic = db.generic_for(matcher.driver());
    for p in db
        .profiles()
        .filter(|p| !p.is_abstract && p.driver == matcher.driver())
        .filter(|p| Some(p.id.as_str()) != generic)
    {
        let Some(block) = p.own_match() else { continue };
        if !matcher.pre_match_applies(block) {
            continue;
        }
        if let Ok(eff) = db.effective_pre_match(&p.id) {
            out.extend(eff.into_iter().map(|(k, v)| (p.id.clone(), k, v)));
        }
    }
    out
}
