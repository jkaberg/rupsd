//! The `outputs.mqtt.*` settings (see docs/settings.md), for
//! `KeyRegistry::add_output("mqtt", ..)`.
use core::time::Duration;
use rupsd_model::settings::{KeySpec, KeyType, L_BU, Scope, SettingValue, StringRule};

fn text(min_len: usize, max_len: usize, allowed: Option<fn(char) -> bool>) -> KeyType {
    KeyType::String(StringRule {
        min_len,
        max_len,
        allowed,
    })
}

fn prefix_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'
}

/// The keys with their defaults and bounds. The port default (1883, or
/// 8883 with `tls`) and the client id default (`rupsd-<node>`) depend on
/// other values, so the caller applies them.
pub fn key_specs() -> Vec<KeySpec> {
    let secs = |n: u64| SettingValue::Duration(Duration::from_secs(n));
    let h = |k: &str, t: KeyType| KeySpec::new(k, t, Scope::Host, L_BU);
    vec![
        h("outputs.mqtt.host", text(1, 253, None)),
        h("outputs.mqtt.port", KeyType::Int)
            .min(SettingValue::Int(1))
            .max(SettingValue::Int(65_535)),
        h("outputs.mqtt.tls", KeyType::Bool).default(SettingValue::Bool(false)),
        h("outputs.mqtt.username", text(1, 64, None)),
        h("outputs.mqtt.password_file", KeyType::Path),
        h("outputs.mqtt.ca_file", KeyType::Path),
        h("outputs.mqtt.client_id", text(1, 64, None)),
        h("outputs.mqtt.heartbeat", KeyType::Duration)
            .default(secs(30))
            .min(secs(5))
            .max(secs(600)),
        h("outputs.mqtt.entity_prefix", text(0, 16, Some(prefix_char))),
        h(
            "outputs.mqtt.commands",
            KeyType::List(Some(&rupsd_types::command::COMMAND_NAMES)),
        )
        .default(SettingValue::List(vec![])),
        h(
            "outputs.mqtt.allow",
            KeyType::List(Some(&["settings", "device_writes", "commands"])),
        )
        .default(SettingValue::List(vec![])),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupsd_model::settings::KeyRegistry;

    #[test]
    fn registers_under_outputs_mqtt() {
        let mut reg = KeyRegistry::core();
        reg.add_output("mqtt", key_specs()).unwrap();
        assert!(reg.get(Scope::Host, "outputs.mqtt.host").is_some());
        assert!(reg.get(Scope::Host, "outputs.mqtt.heartbeat").is_some());
        assert!(reg.get(Scope::Host, "outputs.mqtt.ca_file").is_some());
    }
}
