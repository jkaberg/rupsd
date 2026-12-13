//! `RUPSD_*` environment variables as host keys of `rupsd.yaml`.
//!
//! `RUPSD_POLICY__CHARGE_LOW=30` sets `policy.charge_low`: the prefix goes,
//! `__` separates the levels and the name is lowercased. The value is read
//! as one YAML value (`30`, `true`, `15s`, `[/usr/sbin/x, -y]`). A variable
//! wins over the same key in the file and goes through the same checks;
//! errors name the variable. Only host keys: devices, `device_defaults`,
//! hooks and output users are named entries and stay in YAML. An empty
//! value counts as unset, as compose writes `FOO=` for "not given".

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::settings::{Layer, SettingsError, UserConfig, UserConfigError, flatten};
use crate::yaml::from_yaml_str;

/// Prefix of the variables read as config.
pub const PREFIX: &str = "RUPSD_";

/// `RUPSD_*` names that are not config: the hook environment and the
/// compose `.env` ids. `RUPSD_NODE` is both and means the same.
const RESERVED: &[&str] = &[
    "AFTER_S",
    "BATTERY_CHARGE",
    "BATTERY_RUNTIME",
    "DEADLINE_SECS",
    "DEVICE",
    "DRY_RUN",
    "GID",
    "HOOK",
    "ON_BATTERY_SECS",
    "POWER",
    "REASON",
    "TEST",
    "TEST_SPAWN_GATE",
    "TIMESTAMP",
    "TRIGGER",
    "UID",
];

/// Top-level host keys a variable may set.
const HOST_ROOTS: &[&str] = &[
    "node",
    "runtime",
    "policy",
    "diagnostics",
    "drivers",
    "outputs",
    "actions",
];

/// The origin label of a key set by `var`.
pub fn origin(var: &str) -> String {
    format!("env {var}")
}

fn key_of(var: &str, rest: &str) -> Result<String, String> {
    let parts: Vec<String> = rest.split("__").map(str::to_ascii_lowercase).collect();
    if parts.iter().any(String::is_empty) {
        return Err(format!(
            "{var}: empty level in the name (use `__` between levels)"
        ));
    }
    let root = parts[0].as_str();
    if matches!(root, "devices" | "device_defaults" | "schema") {
        return Err(format!("{var}: `{root}` is set in rupsd.yaml only"));
    }
    if !HOST_ROOTS.contains(&root) {
        return Err(format!(
            "{var}: unknown key `{}` (variables set host keys: {})",
            parts.join("."),
            HOST_ROOTS.join(", ")
        ));
    }
    Ok(parts.join("."))
}

/// The first path at or below `key` that names entries kept in YAML
/// (hooks, output users), with what they are. Walks the value too, since
/// `RUPSD_ACTIONS={hooks: {}}` flattens to nothing.
fn yaml_only(key: &str, v: &Value) -> Option<(String, &'static str)> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.len() >= 2 && parts[0] == "actions" && parts[1] == "hooks" {
        return Some((key.to_owned(), "hooks"));
    }
    if parts.len() >= 3 && parts[0] == "outputs" && parts[2] == "users" {
        return Some((key.to_owned(), "output users"));
    }
    match v {
        Value::Object(m) => m
            .iter()
            .find_map(|(k, v)| yaml_only(&format!("{key}.{k}"), v)),
        _ => None,
    }
}

impl UserConfig {
    /// Lay the `RUPSD_*` variables among `vars` over the host keys.
    /// Other names are ignored.
    pub fn apply_env<I>(&mut self, vars: I) -> Result<(), UserConfigError>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let vars: BTreeMap<String, String> = vars
            .into_iter()
            .filter(|(k, v)| k.starts_with(PREFIX) && !v.is_empty())
            .collect();
        let mut set = BTreeSet::new();
        for (var, text) in &vars {
            let rest = &var[PREFIX.len()..];
            if RESERVED.contains(&rest) {
                continue;
            }
            let err = |key: &str, message: String| {
                UserConfigError::Settings(SettingsError {
                    key: key.to_owned(),
                    layer: Layer::User,
                    origin: origin(var),
                    message,
                })
            };
            let key = key_of(var, rest).map_err(|m| err(rest, m))?;
            let value: Value = from_yaml_str(text).map_err(|e| err(&key, format!("{var}: {e}")))?;
            if let Some((k, what)) = yaml_only(&key, &value) {
                return Err(err(&k, format!("{var}: {what} are set in rupsd.yaml only")));
            }
            let mut items = Vec::new();
            flatten(&key, &value, &mut items);
            for (k, v) in items {
                if !set.insert(k.clone()) {
                    return Err(err(&k, format!("{var}: key set by two variables")));
                }
                self.host.insert(k.clone(), v);
                self.env.insert(k, origin(var));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> UserConfig {
        UserConfig::from_yaml(&format!("schema: 1\n{text}"), "rupsd.yaml").unwrap()
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn sets_nested_keys_with_typed_values() {
        let mut u = user("");
        u.apply_env(env(&[
            ("RUPSD_NODE", "rack1"),
            ("RUPSD_POLICY__CHARGE_LOW", "30"),
            ("RUPSD_OUTPUTS__MQTT__TLS", "true"),
            ("RUPSD_ACTIONS__POWEROFF__COMMAND", "[/usr/sbin/off, -f]"),
            ("PATH", "/bin"),
        ]))
        .unwrap();
        assert_eq!(u.host["node"], Value::from("rack1"));
        assert_eq!(u.host["policy.charge_low"], Value::from(30));
        assert_eq!(u.host["outputs.mqtt.tls"], Value::from(true));
        assert_eq!(
            u.host["actions.poweroff.command"],
            serde_json::json!(["/usr/sbin/off", "-f"])
        );
        assert_eq!(u.env["node"], "env RUPSD_NODE");
        assert_eq!(u.host.len(), 4);
    }

    #[test]
    fn wins_over_the_file() {
        let mut u = user("policy:\n  charge_low: 20\n  stale_after: 15s\n");
        u.apply_env(env(&[("RUPSD_POLICY__CHARGE_LOW", "40")]))
            .unwrap();
        assert_eq!(u.host["policy.charge_low"], Value::from(40));
        assert_eq!(u.host["policy.stale_after"], Value::from("15s"));
        assert!(!u.env.contains_key("policy.stale_after"));
    }

    #[test]
    fn ignores_reserved_and_empty() {
        let mut u = user("");
        u.apply_env(env(&[
            ("RUPSD_HOOK", "x"),
            ("RUPSD_UID", "990"),
            ("RUPSD_POLICY__CHARGE_LOW", ""),
        ]))
        .unwrap();
        assert!(u.host.is_empty());
    }

    #[test]
    fn refuses_what_is_yaml_only_or_unknown() {
        for (var, val) in [
            ("RUPSD_DEVICES__UPS__POWER_VALUE", "1"),
            ("RUPSD_SCHEMA", "1"),
            ("RUPSD_POLCY__CHARGE_LOW", "1"),
            ("RUPSD_POLICY____X", "1"),
            ("RUPSD_ACTIONS__HOOKS__N__COMMAND", "[/bin/true]"),
            ("RUPSD_OUTPUTS__NUT__USERS", "{}"),
            ("RUPSD_ACTIONS", "{hooks: {}}"),
            ("RUPSD_NODE", "[unclosed"),
        ] {
            let e = user("").apply_env(env(&[(var, val)])).unwrap_err();
            assert!(e.to_string().contains(var), "{var}: {e}");
        }
    }

    #[test]
    fn refuses_one_key_from_two_variables() {
        let e = user("")
            .apply_env(env(&[
                ("RUPSD_POLICY", "{charge_low: 3}"),
                ("RUPSD_POLICY__CHARGE_LOW", "4"),
            ]))
            .unwrap_err();
        assert!(e.to_string().contains("two variables"), "{e}");
    }

    #[test]
    fn errors_name_the_variable_through_resolve() {
        let reg = crate::settings::KeyRegistry::core();
        let mut u = user("");
        u.apply_env(env(&[("RUPSD_POLICY__STALE_AFTER", "soon")]))
            .unwrap();
        let e = crate::settings::resolve_host(&reg, &u, "rupsd.yaml").unwrap_err();
        assert!(
            e[0].to_string().contains("env RUPSD_POLICY__STALE_AFTER"),
            "{e:?}"
        );
    }
}
