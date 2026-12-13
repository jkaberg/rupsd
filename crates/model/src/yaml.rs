//! YAML loading for configuration.
//!
//! serde-saphyr 3.0.0 has no dynamic value type, so the
//! document is parsed into a `Tree` newtype around `serde_json::Value`
//! (saphyr checks run while it feeds the visitor), `x-*` keys are stripped
//! from that tree, and the tree is then deserialized into the typed struct.
//! `Tree` rejects a mapping key that repeats once keys are strings, because
//! saphyr compares typed keys: `1: a` and `'1': b` differ for it but both
//! become `"1"` in JSON.
//!
//! Hardening options (all on top of `Options::default()`):
//! - `leading_zero_numbers_as_strings = true`: `0123` stays the string
//!   "0123" instead of silently becoming 123 (and fails for integer fields).
//! - `allow_numeric_underscores = false`: `1_000` is not a number.
//! - `merge_keys = MergeKeyPolicy::Error`: `<<` merge keys are rejected.
//!   Anchors and aliases stay allowed, bounded by the default alias limits.
//! - `reject_unsupported_tags = true`: unknown `!tags` are errors.
//!
//! Options used: `Options::default()` with `strict_booleans = true` (only
//! `true`/`false` spellings are booleans; `no`, `NO`, `yes`, `on` stay
//! strings, so `country: NO` is the string "NO" and `enabled: no` fails for a
//! `bool` field) and `duplicate_keys = DuplicateKeyPolicy::Error` (the
//! default, set explicitly). Native `0x` integer literals already parse
//! into integer fields, so no hex helper is needed.
//!
//! Limits found:
//! - Errors from the typed stage (unknown field, wrong type) come from
//!   `serde_json` and carry no line/column, so they name the key path
//!   instead (`serde_path_to_error`). Syntax and duplicate key errors come
//!   from serde-saphyr and carry the line.
//! - Mapping keys become JSON strings holding the key's source text: the
//!   YAML key `0x2` arrives as `"0x2"`, not `"2"`. Typed integer map keys
//!   (`BTreeMap<u32, _>`) therefore fail; config types use string keys and
//!   parse them (e.g. `enum` transform maps) with their own integer rule.

use std::time::Duration;

use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use serde_saphyr::{DuplicateKeyPolicy, MergeKeyPolicy, Options};
use std::fmt;

/// Failure while loading a YAML document.
#[derive(Debug, thiserror::Error)]
pub enum YamlError {
    /// Syntax, duplicate key or scalar error from the YAML parser, with its
    /// line and column in the message.
    #[error("yaml: {0}")]
    Parse(String),
    /// The document does not match the target type. Names the key path
    /// (`devices.ups1.poll.interval`), since this stage has no line numbers.
    #[error("config: {0}")]
    Shape(String),
}

fn options() -> Options {
    let mut o = Options::default();
    o.strict_booleans = true;
    o.duplicate_keys = DuplicateKeyPolicy::Error;
    o.leading_zero_numbers_as_strings = true;
    o.allow_numeric_underscores = false;
    o.merge_keys = MergeKeyPolicy::Error;
    o.reject_unsupported_tags = true;
    o
}

/// `serde_json::Value` that errors on a mapping key repeated after
/// conversion to a string.
struct Tree(Value);

impl<'de> Deserialize<'de> for Tree {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Tree;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any YAML value")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Tree, E> {
                Ok(Tree(Value::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Tree, E> {
                Ok(Tree(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Tree, E> {
                Ok(Tree(v.into()))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Tree, E> {
                Number::from_f64(v)
                    .map(|n| Tree(Value::Number(n)))
                    .ok_or_else(|| E::custom("non-finite float"))
            }
            fn visit_str<E>(self, v: &str) -> Result<Tree, E> {
                Ok(Tree(Value::String(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Tree, E> {
                Ok(Tree(Value::String(v)))
            }
            fn visit_none<E>(self) -> Result<Tree, E> {
                Ok(Tree(Value::Null))
            }
            fn visit_unit<E>(self) -> Result<Tree, E> {
                Ok(Tree(Value::Null))
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Tree, D::Error> {
                Tree::deserialize(d)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Tree, A::Error> {
                let mut out = Vec::new();
                while let Some(Tree(v)) = seq.next_element()? {
                    out.push(v);
                }
                Ok(Tree(Value::Array(out)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Tree, A::Error> {
                let mut out = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    let Tree(v) = map.next_value()?;
                    if out.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate mapping key `{key}`"
                        )));
                    }
                    out.insert(key, v);
                }
                Ok(Tree(Value::Object(out)))
            }
        }
        d.deserialize_any(V)
    }
}

/// Remove every mapping key starting with `x-`, at any depth.
pub fn strip_extension_keys(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let ext: Vec<String> = map
                .keys()
                .filter(|k| k.starts_with("x-"))
                .cloned()
                .collect();
            for k in ext {
                map.remove(&k);
            }
            map.values_mut().for_each(strip_extension_keys);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_extension_keys),
        _ => {}
    }
}

/// Parse `input`, strip `x-*` keys, and deserialize into `T`.
///
/// `T` should use `#[serde(deny_unknown_fields)]` so unknown keys are errors.
pub fn from_yaml_str<T: DeserializeOwned>(input: &str) -> Result<T, YamlError> {
    let Tree(mut value) = serde_saphyr::from_str_with_options(input, options())
        .map_err(|e| YamlError::Parse(e.to_string()))?;
    strip_extension_keys(&mut value);
    serde_path_to_error::deserialize(value).map_err(|e| {
        let path = e.path().to_string();
        YamlError::Shape(format!("at `{path}`: {}", e.into_inner()))
    })
}

/// Duration text: an unsigned integer followed by `ms`, `s`, `m`, `h` or `d`.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid duration {0:?}: expected <digits><ms|s|m|h|d>, e.g. 2s, 50ms, 15m")]
pub struct DurationError(pub String);

/// Parse `2s`, `50ms`, `15m`, `24h` or `7d`. A bare number is rejected.
pub fn parse_duration(text: &str) -> Result<Duration, DurationError> {
    let err = || DurationError(text.to_owned());
    let split = text.find(|c: char| !c.is_ascii_digit()).ok_or_else(err)?;
    let (digits, unit) = text.split_at(split);
    if digits.is_empty() {
        return Err(err());
    }
    let n: u64 = digits.parse().map_err(|_| err())?;
    let secs_per = |s: u64| n.checked_mul(s).map(Duration::from_secs).ok_or_else(err);
    match unit {
        "ms" => Ok(Duration::from_millis(n)),
        "s" => secs_per(1),
        "m" => secs_per(60),
        "h" => secs_per(3600),
        "d" => secs_per(86400),
        _ => Err(err()),
    }
}

/// `#[serde(with = "rupsd_model::yaml::duration")]` helper.
pub mod duration {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, de::Error};

    /// Deserialize a duration written with a unit.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let text = String::deserialize(d)?;
        super::parse_duration(&text).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Basic {
        country: String,
        #[serde(default)]
        enabled: bool,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Inner {
        a: u8,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Outer {
        inner: Inner,
        list: Vec<Inner>,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Timed {
        #[serde(with = "duration")]
        t: Duration,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Ids {
        vid: u16,
        pid: Vec<u16>,
        bcd_device: u16,
        dec: u16,
    }

    #[test]
    fn country_no_is_a_string() {
        let v: Basic = from_yaml_str("country: NO").unwrap();
        assert_eq!(v.country, "NO");
    }

    #[test]
    fn booleans_are_strict() {
        assert!(from_yaml_str::<Basic>("country: X\nenabled: no").is_err());
        assert!(from_yaml_str::<Basic>("country: X\nenabled: yes").is_err());
        let t: Basic = from_yaml_str("country: X\nenabled: true").unwrap();
        assert!(t.enabled);
        let f: Basic = from_yaml_str("country: X\nenabled: false").unwrap();
        assert!(!f.enabled);
    }

    #[test]
    fn duplicate_keys_rejected() {
        assert!(from_yaml_str::<Basic>("country: A\ncountry: B").is_err());
        let nested = "inner:\n  a: 1\n  a: 2\nlist: []";
        assert!(from_yaml_str::<Outer>(nested).is_err());
    }

    #[test]
    fn extension_keys_stripped_recursively() {
        let doc = "x-top: 1\ninner:\n  a: 1\n  x-n:\n    deep: [1]\nlist:\n  - a: 2\n    x-i: z\n";
        let v: Outer = from_yaml_str(doc).unwrap();
        assert_eq!(v.inner.a, 1);
        assert_eq!(v.list, vec![Inner { a: 2 }]);
    }

    #[test]
    fn other_unknown_keys_still_error() {
        assert!(from_yaml_str::<Basic>("country: X\nbogus: 1").is_err());
        assert!(from_yaml_str::<Basic>("country: X\nxx-a: 1").is_err());
        let doc = "inner:\n  a: 1\n  nope: 1\nlist: []";
        let err = from_yaml_str::<Outer>(doc).unwrap_err().to_string();
        assert!(
            err.contains("inner"),
            "typed errors name the key path: {err}"
        );
    }

    #[test]
    fn durations_parse() {
        for (s, d) in [
            ("2s", Duration::from_secs(2)),
            ("50ms", Duration::from_millis(50)),
            ("15m", Duration::from_secs(900)),
            ("24h", Duration::from_secs(86400)),
            ("7d", Duration::from_secs(604800)),
        ] {
            let v: Timed = from_yaml_str(&format!("t: {s}")).unwrap();
            assert_eq!(v.t, d, "{s}");
        }
    }

    #[test]
    fn bad_durations_rejected() {
        for s in [
            "5",
            "5 s",
            "-1s",
            "1.5s",
            "s",
            "99999999999999999999s",
            "5x",
            "",
        ] {
            assert!(parse_duration(s).is_err(), "{s:?}");
        }
        assert!(parse_duration("18446744073709551615d").is_err());
        assert!(from_yaml_str::<Timed>("t: 5").is_err());
        assert!(from_yaml_str::<Timed>("t: 1.5").is_err());
        assert!(from_yaml_str::<Timed>("t: \"5 s\"").is_err());
    }

    #[test]
    fn hex_and_decimal_integers() {
        let v: Ids =
            from_yaml_str("vid: 0x06da\npid: [0xffff]\nbcd_device: 0x0003\ndec: 1754").unwrap();
        assert_eq!(v.vid, 0x06da);
        assert_eq!(v.pid, vec![0xffff]);
        assert_eq!(v.bcd_device, 3);
        assert_eq!(v.dec, 1754);
        assert!(from_yaml_str::<Ids>("vid: 0x10000\npid: []\nbcd_device: 0\ndec: 0").is_err());
    }

    #[test]
    fn parse_errors_carry_line() {
        let err = from_yaml_str::<Basic>("country: A\ncountry: B").unwrap_err();
        assert!(matches!(err, YamlError::Parse(_)));
        assert!(err.to_string().contains("line 2"), "{err}");
    }

    #[derive(Debug, Deserialize)]
    struct Num {
        #[allow(dead_code)]
        n: u64,
    }

    #[derive(Debug, Deserialize)]
    struct Flt {
        #[allow(dead_code)]
        f: f64,
    }

    #[test]
    fn duplicate_keys_after_stringification_rejected() {
        let a = from_yaml_str::<Value>("1: a\n'1': b").unwrap_err();
        assert!(a.to_string().contains("duplicate"), "{a}");
        assert!(from_yaml_str::<Value>("0x1: a\n'0x1': b").is_err());
    }

    #[test]
    fn alias_bomb_rejected() {
        let mut doc = String::from("a: &a [x,x,x,x,x,x,x,x,x]\n");
        let mut prev = 'a';
        for c in 'b'..='k' {
            let list = format!("*{prev},").repeat(9);
            doc.push_str(&format!("{c}: &{c} [{list}]\n"));
            prev = c;
        }
        assert!(from_yaml_str::<Value>(&doc).is_err());
    }

    #[test]
    fn deep_nesting_rejected() {
        let doc = format!("{}1{}", "[".repeat(100_000), "]".repeat(100_000));
        assert!(from_yaml_str::<Value>(&doc).is_err());
    }

    #[test]
    fn non_finite_floats_rejected() {
        for v in [".nan", ".inf", "-.inf"] {
            assert!(from_yaml_str::<Flt>(&format!("f: {v}")).is_err(), "{v}");
        }
    }

    #[test]
    fn integer_beyond_u64_rejected() {
        assert!(from_yaml_str::<Num>("n: 18446744073709551616").is_err());
        assert!(from_yaml_str::<Num>("n: 18446744073709551615").is_ok());
    }

    #[test]
    fn merge_key_rejected() {
        let doc = "base: &b {a: 1}\ninner:\n  <<: *b\n";
        assert!(from_yaml_str::<Value>(doc).is_err());
    }

    #[test]
    fn unknown_tag_rejected() {
        assert!(from_yaml_str::<Value>("a: !custom 1").is_err());
    }

    #[test]
    fn leading_zero_is_not_a_number() {
        let v: Value = from_yaml_str("n: 0123").unwrap();
        assert_eq!(v["n"], Value::String("0123".into()));
        assert!(from_yaml_str::<Num>("n: 0123").is_err());
    }

    #[test]
    fn numeric_underscores_rejected() {
        assert!(from_yaml_str::<Num>("n: 1_000").is_err());
    }
}
