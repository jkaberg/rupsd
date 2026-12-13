//! Report id lists of a profile's `hid:` block.
//!
//! `hid.skip_reports`: reports a profile never reads. Some firmware
//! exposes vendor reports that are bulk channels, not values. A profile
//! lists their ids; the connection drops them from the descriptor it reads
//! with, so no read plan, path or command reaches them. An id covers every
//! report kind with that id.
//!
//! `hid.input_reports`: ids whose Input report is read beside the Feature
//! report of the same id. By default an id declared both ways is read as
//! Feature only; firmware that sends a value only in the Input report
//! (and answers a GET_REPORT for it) needs the id listed. Opt-in, because
//! firmware that ignores the report type would answer with the Feature
//! bytes, which then decode as wrong but plausible Input values.

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;

use crate::patch::{ReportId, report_id};

/// A higher layer's way to drop an inherited id, the shape a descriptor
/// patch uses for `remove`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Removal {
    report: ReportId,
    #[serde(default)]
    remove: bool,
}

/// One entry: the id to skip, or with `true` the id a layer removes.
fn entry(v: &Value) -> Result<(u8, bool), String> {
    let (raw, remove) = if v.is_object() {
        let r: Removal = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        if !r.remove {
            return Err("an entry is a report id, or `{report, remove: true}`".to_owned());
        }
        (r.report, true)
    } else {
        let r: ReportId = serde_json::from_value(v.clone())
            .map_err(|_| "an entry is a report id, or `{report, remove: true}`".to_owned())?;
        (r, false)
    };
    let id = report_id(raw)?;
    if id == 0 {
        return Err("report 0 is not a report id (1..=255)".to_owned());
    }
    Ok((id, remove))
}

/// The skipped ids of a profile chain (`skip_reports`), see [`ids`].
pub fn from_driver_data<'a>(
    layers: impl IntoIterator<Item = &'a Value>,
) -> Result<BTreeSet<u8>, String> {
    ids(layers, "skip_reports")
}

/// The ids whose Input report is read beside the Feature one
/// (`input_reports`), see [`ids`].
pub fn input_reports<'a>(
    layers: impl IntoIterator<Item = &'a Value>,
) -> Result<BTreeSet<u8>, String> {
    ids(layers, "input_reports")
}

/// The ids a profile chain lists under `key`: each layer's `hid:` block,
/// lowest first. Layers add ids (a set union); an entry with
/// `remove: true` takes an inherited id out. A layer without the key adds
/// nothing.
fn ids<'a>(layers: impl IntoIterator<Item = &'a Value>, key: &str) -> Result<BTreeSet<u8>, String> {
    let mut out = BTreeSet::new();
    for layer in layers {
        let Some(v) = layer.get(key) else {
            continue;
        };
        let list = v.as_array().ok_or(format!("{key} must be a list"))?;
        for (i, e) in list.iter().enumerate() {
            let (id, remove) = entry(e).map_err(|e| format!("{key}[{i}]: {e}"))?;
            if remove {
                out.remove(&id);
            } else {
                out.insert(id);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use serde_json::json;

    #[test]
    fn ids_union_through_layers_and_a_child_removes_one() {
        let layers = [
            json!({"skip_reports": [0xfe, "0xff"]}),
            json!({"host": {}}),
            json!({"skip_reports": [{"report": "0xfe", "remove": true}, 7]}),
        ];
        let got: Vec<u8> = from_driver_data(&layers).unwrap().into_iter().collect();
        assert_eq!(got, [7, 0xff]);
    }

    #[test]
    fn bad_entries_are_errors() {
        for bad in [
            json!({"skip_reports": 3}),
            json!({"skip_reports": [0]}),
            json!({"skip_reports": [256]}),
            json!({"skip_reports": ["x"]}),
            json!({"skip_reports": [{"report": 3}]}),
            json!({"skip_reports": [{"report": 3, "remove": true, "reason": "x"}]}),
            json!({"skip_reports": [[3]]}),
        ] {
            let e = from_driver_data([&bad]).unwrap_err();
            assert!(e.starts_with("skip_reports"), "{bad}: {e}");
            let text = bad.to_string().replace("skip_reports", "input_reports");
            let bad: Value = serde_json::from_str(&text).unwrap();
            let e = input_reports([&bad]).unwrap_err();
            assert!(e.starts_with("input_reports"), "{bad}: {e}");
        }
    }

    #[test]
    fn input_reports_merge_like_skip_reports_and_apart_from_them() {
        let layers = [
            json!({"input_reports": [0x0f, 0x10], "skip_reports": [0xfe]}),
            json!({"input_reports": [{"report": 0x10, "remove": true}]}),
        ];
        let got: Vec<u8> = input_reports(&layers).unwrap().into_iter().collect();
        assert_eq!(got, [0x0f]);
        let skip: Vec<u8> = from_driver_data(&layers).unwrap().into_iter().collect();
        assert_eq!(skip, [0xfe]);
    }
}
