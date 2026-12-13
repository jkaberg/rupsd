//! Canonical registry.
//!
//! Per canonical name (NUT vocabulary): scalar type, unit, kind, category and
//! our own one-line description. Output metadata lives in the output crates.

use rupsd_types::Unit;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// Scalar type of a canonical value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarType {
    Bool,
    Int,
    Float,
    Text,
}

/// What a value is, for outputs to map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Gauge,
    Counter,
    Enum,
    Flag,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Measurement,
    /// A setting or a rating (thresholds, delays, nominal values); not
    /// necessarily writable. Each output maps this to its own notion.
    Config,
    Diagnostic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryEntry {
    pub name: &'static str,
    pub ty: ScalarType,
    pub unit: Option<Unit>,
    pub kind: Kind,
    pub category: Category,
    pub description: &'static str,
    /// The closed list of tokens of an `Enum` variable (lowercase
    /// snake_case, the wire format); empty for every other kind.
    pub tokens: &'static [&'static str],
    /// Default number of decimals of a `Float` variable; `None` otherwise.
    pub decimals: Option<u8>,
}

/// Lowercase, every run of non-alphanumerics one `_`, none at the ends.
fn snake(text: &str) -> String {
    let mut out = String::new();
    for c in text.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_end_matches('_').to_owned()
}

/// Device spellings of `battery.type`, already snake-cased.
const BATTERY_TYPE_ALIASES: &[(&str, &str)] = &[
    ("pbac", "lead_acid"),
    ("pbacid", "lead_acid"),
    ("pb", "lead_acid"),
    ("leadacid", "lead_acid"),
    ("lead", "lead_acid"),
    ("li_ion", "lithium_ion"),
    ("liion", "lithium_ion"),
    ("lion", "lithium_ion"),
    ("lifepo4", "lithium_iron_phosphate"),
    ("lfp", "lithium_iron_phosphate"),
    ("nicd", "nickel_cadmium"),
    ("nimh", "nickel_metal_hydride"),
];

impl RegistryEntry {
    /// The token a device's text stands for: normalised (trimmed, lowercase,
    /// non-alphanumeric runs as `_`), aliased for `battery.type`, and kept
    /// only if it is in the list. `None` for a non-enum or an unknown text.
    pub fn normalise(&self, text: &str) -> Option<&'static str> {
        let t = snake(text);
        let t = match self.name {
            "battery.type" => BATTERY_TYPE_ALIASES
                .iter()
                .find(|(a, _)| *a == t)
                .map_or(t.as_str(), |(_, v)| v),
            _ => t.as_str(),
        };
        self.tokens.iter().find(|k| **k == t).copied()
    }
}

/// True for `raw.<driver>.<path>` names of unmapped driver fields. These are
/// never registry entries.
pub fn is_raw_name(name: &str) -> bool {
    name.starts_with("raw.") && is_valid_name(name)
}

/// Lowercase dot-separated segments of `[a-z0-9_]+`.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// Lookup over the built-in entries, in name order.
#[derive(Debug)]
pub struct Registry {
    entries: BTreeMap<&'static str, &'static RegistryEntry>,
}

impl Registry {
    /// The built-in registry.
    pub fn builtin() -> &'static Registry {
        static REG: OnceLock<Registry> = OnceLock::new();
        REG.get_or_init(|| Registry {
            entries: ENTRIES.iter().map(|e| (e.name, e)).collect(),
        })
    }

    pub fn get(&self, name: &str) -> Option<&'static RegistryEntry> {
        self.entries.get(name).copied()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.entries.contains_key(name)
    }

    /// Entries in name order.
    pub fn iter(&self) -> impl Iterator<Item = &'static RegistryEntry> + '_ {
        self.entries.values().copied()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

static ENTRIES: &[RegistryEntry] = &[
    RegistryEntry {
        name: "battery.capacity",
        ty: ScalarType::Float,
        unit: Some(Unit::Ah),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Design capacity of the battery.",
        tokens: &[],
        decimals: Some(2),
    },
    RegistryEntry {
        name: "battery.charge",
        ty: ScalarType::Int,
        unit: Some(Unit::Percent),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Remaining battery charge as a share of full.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "battery.charge.low",
        ty: ScalarType::Int,
        unit: Some(Unit::Percent),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Charge at or below which the battery counts as low.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "battery.charge.warning",
        ty: ScalarType::Int,
        unit: Some(Unit::Percent),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Charge at or below which the battery raises a warning.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "battery.mfr.date",
        ty: ScalarType::Text,
        unit: None,
        kind: Kind::Text,
        category: Category::Diagnostic,
        description: "Battery manufacture date as the device reports it.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "battery.runtime",
        ty: ScalarType::Int,
        unit: Some(Unit::Seconds),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Estimated time the battery can carry the present load.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "battery.runtime.low",
        ty: ScalarType::Int,
        unit: Some(Unit::Seconds),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Remaining runtime at or below which the battery counts as low.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "battery.temperature",
        ty: ScalarType::Float,
        unit: Some(Unit::Celsius),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Battery temperature.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "battery.type",
        ty: ScalarType::Text,
        unit: None,
        kind: Kind::Enum,
        category: Category::Diagnostic,
        description: "Battery chemistry.",
        tokens: &[
            "lead_acid",
            "lithium_ion",
            "lithium_iron_phosphate",
            "nickel_cadmium",
            "nickel_metal_hydride",
        ],
        decimals: None,
    },
    RegistryEntry {
        name: "battery.voltage",
        ty: ScalarType::Float,
        unit: Some(Unit::V),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Battery terminal voltage.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "battery.voltage.nominal",
        ty: ScalarType::Float,
        unit: Some(Unit::V),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Rated battery voltage.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "input.current",
        ty: ScalarType::Float,
        unit: Some(Unit::A),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Current drawn from the input.",
        tokens: &[],
        decimals: Some(2),
    },
    RegistryEntry {
        name: "input.frequency",
        ty: ScalarType::Float,
        unit: Some(Unit::Hz),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Mains input frequency.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "input.frequency.nominal",
        ty: ScalarType::Float,
        unit: Some(Unit::Hz),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Rated mains input frequency.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "input.transfer.high",
        ty: ScalarType::Int,
        unit: Some(Unit::V),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Input voltage above which the UPS leaves mains.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "input.transfer.low",
        ty: ScalarType::Int,
        unit: Some(Unit::V),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Input voltage below which the UPS leaves mains.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "input.voltage",
        ty: ScalarType::Float,
        unit: Some(Unit::V),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Mains input voltage.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "input.voltage.nominal",
        ty: ScalarType::Float,
        unit: Some(Unit::V),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Rated mains input voltage.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "output.current",
        ty: ScalarType::Float,
        unit: Some(Unit::A),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Current delivered to the load.",
        tokens: &[],
        decimals: Some(2),
    },
    RegistryEntry {
        name: "output.frequency",
        ty: ScalarType::Float,
        unit: Some(Unit::Hz),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Output frequency delivered to the load.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "output.frequency.nominal",
        ty: ScalarType::Float,
        unit: Some(Unit::Hz),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Rated output frequency.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "output.voltage",
        ty: ScalarType::Float,
        unit: Some(Unit::V),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Output voltage delivered to the load.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "output.voltage.nominal",
        ty: ScalarType::Float,
        unit: Some(Unit::V),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Rated output voltage.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "ups.beeper.status",
        ty: ScalarType::Text,
        unit: None,
        kind: Kind::Enum,
        category: Category::Config,
        description: "Audible alarm state: enabled, disabled or muted.",
        tokens: &["enabled", "disabled", "muted"],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.delay.shutdown",
        ty: ScalarType::Int,
        unit: Some(Unit::Seconds),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Delay between a shutdown command and power off.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.delay.start",
        ty: ScalarType::Int,
        unit: Some(Unit::Seconds),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Delay between a start command and power on.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.firmware",
        ty: ScalarType::Text,
        unit: None,
        kind: Kind::Text,
        category: Category::Diagnostic,
        description: "Device firmware version.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.load",
        ty: ScalarType::Int,
        unit: Some(Unit::Percent),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Output load as a share of rated capacity.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.mfr",
        ty: ScalarType::Text,
        unit: None,
        kind: Kind::Text,
        category: Category::Diagnostic,
        description: "Device manufacturer name.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.model",
        ty: ScalarType::Text,
        unit: None,
        kind: Kind::Text,
        category: Category::Diagnostic,
        description: "Device model name.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.power",
        ty: ScalarType::Float,
        unit: Some(Unit::VA),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Apparent power drawn by the load.",
        tokens: &[],
        decimals: Some(0),
    },
    RegistryEntry {
        name: "ups.power.nominal",
        ty: ScalarType::Int,
        unit: Some(Unit::VA),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Rated apparent power.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.realpower",
        ty: ScalarType::Float,
        unit: Some(Unit::W),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Real power drawn by the load.",
        tokens: &[],
        decimals: Some(0),
    },
    RegistryEntry {
        name: "ups.realpower.nominal",
        ty: ScalarType::Int,
        unit: Some(Unit::W),
        kind: Kind::Gauge,
        category: Category::Config,
        description: "Rated real power.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.serial",
        ty: ScalarType::Text,
        unit: None,
        kind: Kind::Text,
        category: Category::Diagnostic,
        description: "Device serial number.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.status",
        ty: ScalarType::Text,
        unit: None,
        kind: Kind::Text,
        category: Category::Measurement,
        description: "Space-separated state flags such as OL, OB and LB.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.temperature",
        ty: ScalarType::Float,
        unit: Some(Unit::Celsius),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Temperature inside the device.",
        tokens: &[],
        decimals: Some(1),
    },
    RegistryEntry {
        name: "ups.test.result",
        ty: ScalarType::Text,
        unit: None,
        kind: Kind::Enum,
        category: Category::Diagnostic,
        description: "Outcome of the last self-test.",
        tokens: &[
            "passed",
            "warning",
            "failed",
            "aborted",
            "in_progress",
            "not_run",
            "scheduled",
        ],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.timer.shutdown",
        ty: ScalarType::Int,
        unit: Some(Unit::Seconds),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Seconds left on a running shutdown countdown; -1 while no countdown runs.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.timer.start",
        ty: ScalarType::Int,
        unit: Some(Unit::Seconds),
        kind: Kind::Gauge,
        category: Category::Measurement,
        description: "Seconds left on a running start countdown; -1 while no countdown runs.",
        tokens: &[],
        decimals: None,
    },
    RegistryEntry {
        name: "ups.type",
        ty: ScalarType::Text,
        unit: None,
        kind: Kind::Enum,
        category: Category::Diagnostic,
        description: "Device class: offline, line-interactive or online.",
        tokens: &["offline", "line_interactive", "online"],
        decimals: None,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    fn reg() -> &'static Registry {
        Registry::builtin()
    }

    #[test]
    fn names_follow_the_rule_and_are_unique() {
        assert!(!ENTRIES.is_empty());
        let mut seen = std::collections::BTreeSet::new();
        for e in ENTRIES {
            assert!(is_valid_name(e.name), "bad name {}", e.name);
            assert!(!is_raw_name(e.name), "raw name {}", e.name);
            assert!(seen.insert(e.name), "duplicate {}", e.name);
            assert!(!e.description.is_empty(), "no description {}", e.name);
        }
        assert_eq!(reg().len(), ENTRIES.len());
    }

    #[test]
    fn name_rules() {
        assert!(is_valid_name("battery.charge.low"));
        assert!(is_valid_name("raw.ppc.ups_x"));
        assert!(!is_valid_name("Battery.charge"));
        assert!(!is_valid_name("battery..charge"));
        assert!(!is_valid_name("battery.charge."));
        assert!(!is_valid_name("battery-charge"));
        assert!(!is_valid_name(""));
        assert!(is_raw_name("raw.ppc.ups_x"));
        assert!(!is_raw_name("rawx.a"));
        assert!(!is_raw_name("battery.charge"));
        assert!(!is_raw_name("raw.Bad"));
    }

    #[test]
    fn iteration_is_sorted() {
        let names: Vec<_> = reg().iter().map(|e| e.name).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted);
        assert!(!reg().contains("raw.ppc.x"));
        assert_eq!(reg().get("ups.load").map(|e| e.name), Some("ups.load"));
    }

    const MVP_NAMES: &[&str] = &[
        "battery.charge",
        "battery.runtime",
        "battery.voltage",
        "battery.type",
        "input.voltage",
        "input.voltage.nominal",
        "input.frequency.nominal",
        "output.voltage",
        "output.frequency",
        "ups.load",
        "ups.power.nominal",
        "ups.status",
        "ups.beeper.status",
        "ups.test.result",
        "ups.delay.shutdown",
        "ups.delay.start",
        "ups.mfr",
        "ups.model",
        "ups.serial",
        "battery.charge.low",
        "battery.charge.warning",
        "battery.runtime.low",
        "battery.voltage.nominal",
        "battery.mfr.date",
        "input.frequency",
        "input.transfer.low",
        "input.transfer.high",
        "output.voltage.nominal",
        "output.frequency.nominal",
        "ups.realpower",
        "ups.realpower.nominal",
        "ups.timer.shutdown",
        "ups.timer.start",
        "ups.firmware",
        "ups.type",
    ];

    /// Names the generic mapping covers; the fixture mapping itself is tested with the
    /// profiles (snapshot acceptance), not in the core.
    #[test]
    fn mvp_names_present() {
        for name in MVP_NAMES {
            assert!(reg().contains(name), "missing {name}");
        }
    }

    /// Apparent power, temperatures, capacity and currents: informational
    /// gauges with their unit.
    #[test]
    fn power_temperature_capacity_and_current_entries() {
        for (name, unit, cat) in [
            ("ups.power", Unit::VA, Category::Measurement),
            ("ups.temperature", Unit::Celsius, Category::Measurement),
            ("battery.temperature", Unit::Celsius, Category::Measurement),
            ("battery.capacity", Unit::Ah, Category::Config),
            ("input.current", Unit::A, Category::Measurement),
            ("output.current", Unit::A, Category::Measurement),
        ] {
            let e = reg().get(name).unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(e.unit, Some(unit), "{name}");
            assert_eq!(e.category, cat, "{name}");
            assert_eq!(e.kind, Kind::Gauge, "{name}");
            assert_eq!(e.ty, ScalarType::Float, "{name}");
        }
    }

    #[test]
    fn kinds_and_units_are_sane() {
        for e in reg().iter() {
            let n = e.name;
            let want = if n.contains(".voltage") {
                Some(Unit::V)
            } else if n.contains(".frequency") {
                Some(Unit::Hz)
            } else if n.starts_with("battery.charge") || n == "ups.load" {
                Some(Unit::Percent)
            } else if n.starts_with("battery.runtime") {
                Some(Unit::Seconds)
            } else if n.contains(".realpower") {
                Some(Unit::W)
            } else if n.starts_with("ups.power") {
                Some(Unit::VA)
            } else if n.contains(".current") {
                Some(Unit::A)
            } else if n.contains(".temperature") {
                Some(Unit::Celsius)
            } else if n.starts_with("battery.capacity") {
                Some(Unit::Ah)
            } else {
                None
            };
            if want.is_some() {
                assert_eq!(e.unit, want, "unit of {n}");
            }
            if e.kind == Kind::Text {
                assert_eq!(e.unit, None, "text with unit {n}");
                assert_eq!(e.ty, ScalarType::Text, "text type {n}");
            }
            if e.kind == Kind::Flag {
                assert_eq!(e.ty, ScalarType::Bool, "flag type {n}");
            }
            if e.ty == ScalarType::Text {
                assert_eq!(e.unit, None, "text-typed with unit {n}");
            }
        }
    }

    #[test]
    fn enum_entries_carry_closed_snake_case_token_lists() {
        for e in ENTRIES {
            if e.kind == Kind::Enum {
                assert!(!e.tokens.is_empty(), "{} has no tokens", e.name);
                assert_eq!(e.ty, ScalarType::Text, "{}", e.name);
                for t in e.tokens {
                    assert!(
                        !t.is_empty()
                            && t.bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                            && !t.starts_with('_')
                            && !t.ends_with('_')
                            && !t.contains("__"),
                        "{}: bad token {t}",
                        e.name
                    );
                    assert_ne!(*t, "unknown", "{}", e.name);
                }
            } else {
                assert!(e.tokens.is_empty(), "{} is not an enum", e.name);
            }
        }
        let tokens = |n: &str| reg().get(n).unwrap().tokens.to_vec();
        assert_eq!(
            tokens("ups.beeper.status"),
            ["enabled", "disabled", "muted"]
        );
        assert_eq!(
            tokens("ups.test.result"),
            [
                "passed",
                "warning",
                "failed",
                "aborted",
                "in_progress",
                "not_run",
                "scheduled"
            ]
        );
        assert_eq!(
            tokens("battery.type"),
            [
                "lead_acid",
                "lithium_ion",
                "lithium_iron_phosphate",
                "nickel_cadmium",
                "nickel_metal_hydride"
            ]
        );
        assert_eq!(
            tokens("ups.type"),
            ["offline", "line_interactive", "online"]
        );
        assert_eq!(reg().get("ups.status").unwrap().kind, Kind::Text);
    }

    #[test]
    fn float_entries_have_the_default_decimals() {
        for e in ENTRIES {
            if e.ty == ScalarType::Float {
                let want = match e.unit {
                    Some(Unit::V | Unit::Hz) => 1,
                    Some(Unit::W | Unit::VA) => 0,
                    Some(Unit::Celsius) => 1,
                    _ => 2,
                };
                assert_eq!(e.decimals, Some(want), "{}", e.name);
            } else {
                assert_eq!(e.decimals, None, "{}", e.name);
            }
        }
    }

    #[test]
    fn normalise_maps_spellings_to_tokens() {
        let bt = reg().get("battery.type").unwrap();
        for (raw, want) in [
            ("PbAc ", Some("lead_acid")),
            ("PbAcid", Some("lead_acid")),
            ("LiFePO4", Some("lithium_iron_phosphate")),
            ("Li-ion", Some("lithium_ion")),
            ("NiMH", Some("nickel_metal_hydride")),
            ("NiCd", Some("nickel_cadmium")),
            ("lead_acid", Some("lead_acid")),
            ("mystery", None),
        ] {
            assert_eq!(bt.normalise(raw), want, "{raw}");
        }
        let t = reg().get("ups.test.result").unwrap();
        assert_eq!(t.normalise(" In Progress "), Some("in_progress"));
        assert_eq!(t.normalise("pbac"), None);
        assert_eq!(t.normalise("unknown"), None);
    }
}
