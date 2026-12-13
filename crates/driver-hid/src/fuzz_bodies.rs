//! Bodies of the fuzz targets, shared with the stable corpus replay test.
//!
//! None of these may panic on any input.

use crate::codec::{decode, decode_array, extract_raw, insert_raw};
use crate::descriptor::parse;
use crate::fixture::HidFixture;
use crate::path::PathIndex;

/// Usage paths built per array; arrays can name 64k usages.
const MAX_USAGE_PATHS: usize = 64;

/// Parse arbitrary bytes as a report descriptor and build every path.
pub fn descriptor(data: &[u8]) {
    let Ok(desc) = parse(data) else { return };
    for f in &desc.fields {
        let _ = f.path();
    }
    for a in &desc.arrays {
        let _ = a.path();
        for (_, p) in a.usage_paths().take(MAX_USAGE_PATHS) {
            let _ = p.as_str();
        }
    }
    let idx = PathIndex::new(&desc);
    for p in idx.field_paths() {
        let _ = idx.fields(p.as_str());
    }
}

/// Input layout: two bytes (big endian) of descriptor length, the
/// descriptor, then the report.
pub fn codec(data: &[u8]) {
    let Some((len, rest)) = data.split_first_chunk::<2>() else {
        return;
    };
    let len = usize::from(u16::from_be_bytes(*len)).min(rest.len());
    let (desc, report) = rest.split_at(len);
    let Ok(desc) = parse(desc) else { return };
    let mut copy = report.to_vec();
    for f in &desc.fields {
        let _ = decode(f, report);
        if let Ok(raw) = extract_raw(f, report)
            && insert_raw(f, &mut copy, raw).is_ok()
        {
            assert_eq!(extract_raw(f, &copy), Ok(raw));
        }
    }
    for a in &desc.arrays {
        let _ = decode_array(a, report);
    }
}

/// Parse arbitrary text as a fixture dump.
pub fn fixture(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let _ = HidFixture::parse(&text);
}
