//! The `outputs.nut.*` settings (see docs/settings.md), for
//! `KeyRegistry::add_output("nut", ..)`. `outputs.nut.users` is a map of
//! user-named entries, not a key: the config loader hands it to
//! [`crate::config::parse_users`].
use core::time::Duration;
use rupsd_model::settings::{KeySpec, KeyType, L_BU, Scope, SettingValue, StringRule};

/// The most `outputs.nut.hostsync` may be.
pub const MAX_HOSTSYNC: Duration = Duration::from_secs(120);

pub fn key_specs() -> Vec<KeySpec> {
    let secs = |n: u64| SettingValue::Duration(Duration::from_secs(n));
    let int = SettingValue::Int;
    let h = |k: &str, t: KeyType| KeySpec::new(k, t, Scope::Host, L_BU);
    let count = |k: &str, default: i64, max: i64| {
        h(k, KeyType::Int)
            .default(int(default))
            .min(int(1))
            .max(int(max))
    };
    vec![
        h("outputs.nut.enabled", KeyType::Bool).default(SettingValue::Bool(false)),
        h(
            "outputs.nut.listen",
            KeyType::String(StringRule {
                min_len: 3,
                max_len: 255,
                allowed: None,
            }),
        )
        .default(SettingValue::Str("127.0.0.1:3493".into())),
        h("outputs.nut.allow", KeyType::List(None)).default(SettingValue::List(vec![])),
        count("outputs.nut.limits.connections", 64, 4096),
        count("outputs.nut.limits.per_address", 8, 4096),
        h("outputs.nut.limits.reserved", KeyType::Int)
            .default(int(4))
            .min(int(0))
            .max(int(4096)),
        h("outputs.nut.limits.pre_login_timeout", KeyType::Duration)
            .default(secs(10))
            .min(secs(1))
            .max(secs(300)),
        h("outputs.nut.limits.idle_timeout", KeyType::Duration)
            .default(secs(120))
            .min(secs(5))
            .max(secs(3600)),
        h("outputs.nut.limits.max_line", KeyType::Int)
            .default(int(1024))
            .min(int(64))
            .max(int(65_536)),
        h("outputs.nut.hostsync", KeyType::Duration)
            .default(secs(15))
            .min(secs(0))
            .max(SettingValue::Duration(MAX_HOSTSYNC)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupsd_model::settings::KeyRegistry;

    #[test]
    fn registers_under_outputs_nut() {
        let mut reg = KeyRegistry::core();
        reg.add_output("nut", key_specs()).unwrap();
        for k in [
            "outputs.nut.enabled",
            "outputs.nut.listen",
            "outputs.nut.limits.idle_timeout",
        ] {
            assert!(reg.get(Scope::Host, k).is_some(), "{k}");
        }
    }
}
