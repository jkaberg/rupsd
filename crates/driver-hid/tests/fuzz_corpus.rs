//! Replays the fuzz seed corpus as ordinary stable tests.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rupsd_driver_hid::fuzz_bodies;
use std::path::PathBuf;

fn replay(target: &str, body: fn(&[u8])) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/corpus")
        .join(target);
    let mut n = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            body(&std::fs::read(&path).unwrap());
            n += 1;
        }
    }
    assert!(n > 0, "empty corpus {}", dir.display());
}

#[test]
fn descriptor_corpus() {
    replay("descriptor", fuzz_bodies::descriptor);
}

#[test]
fn codec_corpus() {
    replay("codec", fuzz_bodies::codec);
}

#[test]
fn fixture_corpus() {
    replay("fixture", fuzz_bodies::fixture);
}
