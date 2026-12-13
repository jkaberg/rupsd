//! `rupsd explain` offline: config file + fixture, no device access. The
//! control-socket `explain` op reuses `rupsd_model::explain::report`.

use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::profiles::{EMBEDDED, HidIdentity, HidMatcher, driver_spec};
use rupsd_model::explain::{ExplainInput, SpecLayer, report};
use rupsd_model::profile_db::{Origin, ProfileDb, select};
use rupsd_model::settings::{DeviceInputs, Layer, UserConfig, resolve_device, resolve_host};
use rupsd_model::variables::Layer as VarLayer;

/// Render the explain report; `Err` is a message for stderr (exit 1).
pub fn run(
    config_text: &str,
    config_name: &str,
    fixture_text: &str,
    device: Option<&str>,
    key: Option<&str>,
    json: bool,
) -> Result<String, String> {
    let user = UserConfig::from_yaml(config_text, config_name).map_err(|e| e.to_string())?;
    let fixture = HidFixture::parse(fixture_text).map_err(|e| format!("fixture: {e}"))?;
    let name = match (device, user.devices.len()) {
        (Some(d), _) => d.to_owned(),
        (None, 0) => "device".to_owned(),
        (None, 1) => user.devices.keys().next().cloned().unwrap_or_default(),
        (None, _) => return Err("several devices in the config: pass --device <name>".into()),
    };
    if device.is_some() && !user.devices.is_empty() && !user.devices.contains_key(&name) {
        return Err(format!("no device {name} in {config_name}"));
    }
    let entry = user.devices.get(&name).cloned().unwrap_or_default();
    let ident = HidIdentity::from_fixture(&fixture).ok_or("fixture carries no VID:PID")?;
    let src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    let db = ProfileDb::new(&[driver_spec()], &src);
    let sel = select(&db, &HidMatcher::new(ident), entry.profile.as_deref());
    if let Some(e) = &sel.error {
        eprintln!("rupsd explain: profile selection: {e}");
    }
    let chain = match &sel.profile {
        Some(p) => db.chain(&p.id).map_err(|e| e.to_string())?,
        None => vec![],
    };
    // The daemon's registry: the keys of every driver, output and action,
    // so a real rupsd.yaml reads as it does at start.
    let reg = crate::daemon::config::registry().map_err(|e| e.to_string())?;
    let fmt_errs = |v: Vec<rupsd_model::settings::SettingsError>| {
        v.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let host = resolve_host(&reg, &user, config_name).map_err(fmt_errs)?;
    let eff = resolve_device(
        &reg,
        &host,
        &DeviceInputs {
            name: &name,
            driver: "hid",
            chain: &chain,
            user: &user,
            user_source: config_name,
        },
    )
    .map_err(fmt_errs)?;
    let profile_layers: Vec<VarLayer> = chain.iter().map(|p| VarLayer::from_profile(p)).collect();
    let user_layer = VarLayer::from_device(&entry);
    let mut layers: Vec<SpecLayer<'_>> = chain
        .iter()
        .zip(&profile_layers)
        .map(|(p, v)| SpecLayer {
            label: &p.id,
            layer: Layer::Profile,
            vars: v,
        })
        .collect();
    layers.push(SpecLayer {
        label: config_name,
        layer: Layer::User,
        vars: &user_layer,
    });
    let mut rep = report(&ExplainInput {
        device: &name,
        profile: sel.profile.map(|p| p.id.as_str()),
        how: sel.how,
        host: &host,
        settings: &eff,
        spec_layers: &layers,
    });
    if let Some(k) = key {
        rep.filter(k);
    }
    Ok(if json { rep.to_json() } else { rep.to_text() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> String {
        std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/powerwalker/06da-ffff-vi-1200-shl/replay.dump"
        ))
        .unwrap()
    }

    #[test]
    fn explains_a_fixture_offline_with_the_matched_profile() {
        let out = run("schema: 1\n", "rupsd.yaml", &fixture(), None, None, false).unwrap();
        assert!(out.contains("profile = "), "{out}");
        assert!(
            out.contains("policy.charge_low = 30  [B: built-in]"),
            "{out}"
        );
    }

    #[test]
    fn user_override_and_key_filter() {
        let cfg = "schema: 1\ndevices:\n  ups:\n    driver: hid\n    policy.charge_low: 50\n";
        let out = run(
            cfg,
            "rupsd.yaml",
            &fixture(),
            Some("ups"),
            Some("policy.charge_low"),
            true,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["settings"].as_array().unwrap().len(), 1);
        assert_eq!(v["settings"][0]["layer"], "U");
    }

    /// A real `rupsd.yaml` has outputs and actions too: explain reads it
    /// as the daemon does (found checking the live config).
    #[test]
    fn a_full_config_with_outputs_and_actions_is_read() {
        let cfg = "schema: 1\nnode: n\noutputs:\n  mqtt:\n    host: mqtt\n    port: 1883\n    username: u\n    password_file: /etc/rupsd/mqtt.pass\n  nut:\n    enabled: true\nactions:\n  poweroff:\n    enabled: false\n    backend: logind\ndevices:\n  ups:\n    match: { hid: { vid: 0x06da, pid: 0xffff } }\n    power_value: 1\npolicy:\n  charge_low: 30\n";
        let out =
            run(cfg, "rupsd.yaml", &fixture(), None, None, false).unwrap_or_else(|e| panic!("{e}"));
        assert!(out.contains("profile = "), "{out}");
    }

    #[test]
    fn bad_input_is_an_error() {
        assert!(run("schema: 9\n", "c", &fixture(), None, None, false).is_err());
        assert!(run("schema: 1\n", "c", "garbage", None, None, false).is_err());
        let two = "schema: 1\ndevices:\n  a: { driver: hid }\n  b: { driver: hid }\n";
        assert!(run(two, "c", &fixture(), None, None, false).is_err());
    }
}
