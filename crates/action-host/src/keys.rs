//! The `actions.poweroff.*` settings (see docs/settings.md), for
//! `KeyRegistry::add_action("poweroff", ..)`.
use core::time::Duration;
use rupsd_model::settings::{KeySpec, KeyType, L_BU, Scope, SettingValue};

/// The keys with their defaults and bounds.
pub fn key_specs() -> Vec<KeySpec> {
    let secs = |n: u64| SettingValue::Duration(Duration::from_secs(n));
    let h = |k: &str, t: KeyType| KeySpec::new(k, t, Scope::Host, L_BU);
    vec![
        h("actions.poweroff.enabled", KeyType::Bool).default(SettingValue::Bool(false)),
        h(
            "actions.poweroff.backend",
            KeyType::Enum(&["logind", "command"]),
        )
        .default(SettingValue::Str("logind".into())),
        h("actions.poweroff.command", KeyType::Argv),
        h("actions.poweroff.attempt_timeout", KeyType::Duration)
            .default(secs(15))
            .min(secs(2))
            .max(secs(120)),
        h("actions.poweroff.wake_after", KeyType::Duration)
            .min(secs(60))
            .max(secs(86_400)),
        h("actions.poweroff.host_stop_time", KeyType::Duration)
            .default(secs(60))
            .min(secs(10))
            .max(secs(600)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupsd_model::settings::KeyRegistry;

    #[test]
    fn registers_under_actions_poweroff() {
        let mut reg = KeyRegistry::core();
        reg.add_action("poweroff", key_specs()).unwrap();
        assert!(reg.get(Scope::Host, "actions.poweroff.enabled").is_some());
        assert!(
            reg.get(Scope::Host, "actions.poweroff.wake_after")
                .is_some()
        );
    }
}
