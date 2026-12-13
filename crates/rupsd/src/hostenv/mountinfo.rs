//! `/proc/self/mountinfo` parsing (proc(5)), for the Docker state dir rule.

use std::path::{Path, PathBuf};

/// One mount: where it is and its per-mount options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub point: PathBuf,
    pub options: String,
    pub fstype: String,
}

/// Octal escapes (`\040`) of mountinfo fields.
fn unescape(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let oct = b
            .get(i + 1..i + 4)
            .filter(|d| d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match (b[i], oct) {
            (b'\\', Some(d)) => {
                let v = d.iter().fold(0u32, |a, c| a * 8 + u32::from(c - b'0'));
                out.push(u8::try_from(v & 0xff).unwrap_or(b'?'));
                i += 4;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(' ').collect();
            let sep = f.iter().skip(6).position(|x| *x == "-")? + 6;
            Some(Mount {
                fstype: (*f.get(sep + 1)?).to_owned(),
                point: PathBuf::from(unescape(f.get(4)?)),
                options: (*f.get(5)?).to_owned(),
            })
        })
        .collect()
}

/// The mount holding `path`: the longest mount point that is a prefix.
pub fn containing<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.point))
        .max_by_key(|m| m.point.components().count())
}
