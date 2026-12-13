//! Profile schema 1. Driver-agnostic: the
//! `match` blocks, the driver's own data and most pipeline specs stay opaque
//! (`serde_json::Value`) until the driver or a later stage types them.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::yaml::{YamlError, from_yaml_str};

/// Load failure of one profile.
#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    #[error(transparent)]
    Yaml(#[from] YamlError),
    #[error("unsupported schema {0}, expected 1")]
    Schema(i64),
    #[error("profile: {0}")]
    Shape(String),
}

pub use rupsd_types::command::{COMMAND_NAMES, CommandMapping, ReadBack};

/// Keys profiles no longer take. A profile or user entry still carrying
/// one fails to load with [`removed_key`] rather than a bare unknown-key
/// error.
pub const REMOVED_KEYS: [&str; 4] = ["reason", "evidence", "profile_status", "capability"];

/// The load error for the removed `key` under `at` (empty at top level).
pub fn removed_key(at: &str, key: &str) -> String {
    let dot = if at.is_empty() { "" } else { "." };
    format!(
        "{at}{dot}{key}: removed; profiles carry only what rupsd uses, say why in a YAML comment"
    )
}

/// The first removed key among `keys`, as a load error.
pub fn check_removed<'a>(
    at: &str,
    mut keys: impl Iterator<Item = &'a String>,
) -> Result<(), String> {
    match keys.find(|k| REMOVED_KEYS.contains(&k.as_str())) {
        Some(k) => Err(removed_key(at, k)),
        None => Ok(()),
    }
}

/// Parse and validate a `commands:` block (names and shape).
fn parse_commands(v: &Value) -> Result<Vec<CommandMapping>, String> {
    let Value::Object(map) = v else {
        return Err("commands: must be a mapping".into());
    };
    let mut out = Vec::new();
    for (name, spec) in map {
        if !COMMAND_NAMES.contains(&name.as_str()) {
            return Err(format!(
                "commands.{name}: not a command rupsd knows (one of {})",
                COMMAND_NAMES.join(", ")
            ));
        }
        let Value::Object(spec) = spec else {
            return Err(format!("commands.{name}: must be a mapping"));
        };
        check_removed(&format!("commands.{name}"), spec.keys())?;
        if let Some(r) = spec.get("remove") {
            if r != &Value::Bool(true) {
                return Err(format!("commands.{name}.remove: only `true`"));
            }
            if spec.len() > 1 {
                return Err(format!(
                    "commands.{name}: remove: true cannot be combined with other keys"
                ));
            }
            continue;
        }
        if let Some(k) = spec
            .keys()
            .find(|k| !matches!(k.as_str(), "write" | "value" | "readback"))
        {
            return Err(format!("commands.{name}: unknown key `{k}`"));
        }
        let write: Vec<String> = match spec.get("write") {
            Some(Value::Array(a)) if !a.is_empty() => a
                .iter()
                .map(|p| p.as_str().map(String::from))
                .collect::<Option<_>>()
                .ok_or_else(|| format!("commands.{name}.write: paths must be strings"))?,
            _ => {
                return Err(format!(
                    "commands.{name}.write: a non-empty list of usage paths"
                ));
            }
        };
        let value = spec
            .get("value")
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("commands.{name}.value: an integer"))?;
        let readback = match spec.get("readback") {
            None => default_readback(name),
            Some(Value::String(s)) if s == "none" => ReadBack::Off,
            Some(Value::Array(a)) if !a.is_empty() => ReadBack::Accept(
                a.iter()
                    .map(Value::as_i64)
                    .collect::<Option<_>>()
                    .ok_or_else(|| format!("commands.{name}.readback: integers"))?,
            ),
            Some(_) => {
                return Err(format!(
                    "commands.{name}.readback: `none` or a list of integers"
                ));
            }
        };
        out.push(CommandMapping {
            name: name.clone(),
            write,
            value,
            readback,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// What a command's read-back may show unless the profile says otherwise.
/// The HID Test usage reads a result code (1 passed, 2 warning, 3 error,
/// 4 aborted, 5 in progress, 6 none), not the written value.
fn default_readback(name: &str) -> ReadBack {
    match name {
        "test.battery.start.quick" => ReadBack::Accept(vec![5, 1, 2, 3]),
        "test.battery.stop" => ReadBack::Accept(vec![4, 6, 1, 2, 3]),
        _ => ReadBack::Written,
    }
}

/// One `pre_match:` entry.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreMatchEntry {
    pub value: Value,
}

/// `identity:` block.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    #[serde(default)]
    pub model_name: Option<String>,
    /// `None` when the profile does not set it, so an explicit `false` can
    /// override an inherited `true`.
    #[serde(default)]
    pub serial_is_garbage: Option<bool>,
}

/// `host.kernel_driver` value: keep the kernel HID driver off the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KernelDriver {
    Ignore,
}

/// `host.autosuspend` value: disable USB autosuspend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Autosuspend {
    Off,
}

/// One `host:` entry.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostEntry<T> {
    pub value: T,
}

/// `<driver>.host:` block, rendered into the shipped udev and modprobe
/// files.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    #[serde(default)]
    pub kernel_driver: Option<HostEntry<KernelDriver>>,
    #[serde(default)]
    pub autosuspend: Option<HostEntry<Autosuspend>>,
}

/// A profile's host setup, as plain values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EffectiveHost {
    pub kernel_driver: Option<KernelDriver>,
    pub autosuspend: Option<Autosuspend>,
}

/// A removed key in any entry of the `block` mapping (`pre_match`, `host`,
/// `variables`).
fn check_entries(block: &str, v: Option<&Value>) -> Result<(), String> {
    let Some(Value::Object(m)) = v else {
        return Ok(());
    };
    for (k, e) in m {
        if let Value::Object(e) = e {
            check_removed(&format!("{block}.{k}"), e.keys())?;
        }
    }
    Ok(())
}

/// A `reason` or `evidence` key anywhere in a nested block (`settings`,
/// `status`), where entries may sit at any depth (`{ value }` beside
/// dotted or nested names).
fn check_tree(at: &str, v: &Value) -> Result<(), String> {
    let Value::Object(m) = v else {
        return Ok(());
    };
    if let Some(k) = m
        .keys()
        .find(|k| matches!(k.as_str(), "reason" | "evidence"))
    {
        return Err(removed_key(at, k));
    }
    for (k, e) in m {
        check_tree(&format!("{at}.{k}"), e)?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    schema: i64,
    profile_version: u32,
    id: String,
    #[serde(default)]
    extends: Option<String>,
    #[serde(default, rename = "abstract")]
    is_abstract: bool,
    #[serde(default)]
    status: BTreeMap<String, Value>,
    driver: String,
    #[serde(default, rename = "match")]
    match_blocks: BTreeMap<String, Value>,
    #[serde(default)]
    pre_match: BTreeMap<String, PreMatchEntry>,
    #[serde(default)]
    identity: Identity,
    #[serde(default)]
    settings: BTreeMap<String, Value>,
    #[serde(default)]
    variables: BTreeMap<String, Value>,
    #[serde(default)]
    commands: Option<Value>,
    #[serde(default)]
    capabilities: Option<Value>,
}

/// A typed profile. `status:` holds status semantics.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub profile_version: u32,
    pub id: String,
    pub extends: Option<String>,
    pub is_abstract: bool,
    pub driver: String,
    /// `match:` keyed by driver id.
    pub match_blocks: BTreeMap<String, Value>,
    pub pre_match: BTreeMap<String, PreMatchEntry>,
    pub identity: Identity,
    pub settings: BTreeMap<String, Value>,
    pub variables: BTreeMap<String, Value>,
    /// Status flag specs (typed in a later task).
    pub status_flags: BTreeMap<String, Value>,
    pub commands: Option<Value>,
    pub capabilities: Option<Value>,
    /// The top-level key named by `driver`, kept opaque.
    pub driver_data: Option<Value>,
    /// `<driver>.host:` (typed; also stays inside `driver_data`).
    pub host: Host,
}

impl Profile {
    /// Parse one profile document.
    pub fn from_yaml(text: &str) -> Result<Profile, ProfileError> {
        let Value::Object(mut map) = from_yaml_str::<Value>(text)? else {
            return Err(ProfileError::Shape("top level must be a mapping".into()));
        };
        // Read the schema first so a future schema reports as such, not as a
        // shape error against schema 1.
        if let Some(n) = map.get("schema").and_then(Value::as_i64)
            && n != 1
        {
            return Err(ProfileError::Schema(n));
        }
        check_removed("", map.keys()).map_err(ProfileError::Shape)?;
        check_entries("pre_match", map.get("pre_match")).map_err(ProfileError::Shape)?;
        check_entries("variables", map.get("variables")).map_err(ProfileError::Shape)?;
        for block in ["settings", "status"] {
            if let Some(v) = map.get(block) {
                check_tree(block, v).map_err(ProfileError::Shape)?;
            }
        }
        let driver = map.get("driver").and_then(Value::as_str).map(String::from);
        let driver_data = driver.and_then(|d| map.remove(&d));
        let raw: Raw = serde_path_to_error::deserialize(Value::Object(map))
            .map_err(|e| ProfileError::Shape(format!("{}: {}", e.path(), e.inner())))?;
        if raw.schema != 1 {
            // Unreachable for integers; kept for completeness.
            return Err(ProfileError::Schema(raw.schema));
        }
        let host = match driver_data.as_ref().and_then(|d| d.get("host")) {
            None => Host::default(),
            Some(v) => {
                check_entries("host", Some(v)).map_err(ProfileError::Shape)?;
                let h: Host = serde_path_to_error::deserialize(v.clone()).map_err(|e| {
                    ProfileError::Shape(format!("host.{}: {}", e.path(), e.inner()))
                })?;
                h
            }
        };
        if let Some(c) = &raw.commands {
            parse_commands(c).map_err(ProfileError::Shape)?;
        }
        let status_flags = raw.status;
        Ok(Profile {
            profile_version: raw.profile_version,
            id: raw.id,
            extends: raw.extends,
            is_abstract: raw.is_abstract,
            driver: raw.driver,
            match_blocks: raw.match_blocks,
            pre_match: raw.pre_match,
            identity: raw.identity,
            settings: raw.settings,
            variables: raw.variables,
            status_flags,
            commands: raw.commands,
            capabilities: raw.capabilities,
            driver_data,
            host,
        })
    }

    /// This profile's own command mappings, sorted by name.
    pub fn command_mappings(&self) -> Vec<CommandMapping> {
        // Validated at load; a profile built by hand may differ.
        self.commands
            .as_ref()
            .and_then(|v| parse_commands(v).ok())
            .unwrap_or_default()
    }

    /// Command names this profile drops from its parents
    /// (`commands.<name>: { remove: true }`), sorted.
    pub fn removed_commands(&self) -> Vec<String> {
        let Some(Value::Object(map)) = &self.commands else {
            return Vec::new();
        };
        map.iter()
            .filter(|(_, spec)| spec.get("remove") == Some(&Value::Bool(true)))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// This profile's `match` block for its own driver.
    pub fn own_match(&self) -> Option<&Value> {
        self.match_blocks.get(&self.driver)
    }
}
