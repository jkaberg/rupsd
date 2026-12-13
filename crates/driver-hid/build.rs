//! Embeds every profile under the repository's `profiles/` tree: writes
//! `$OUT_DIR/embedded_profiles.rs` with one `(relative path, include_str!)`
//! entry per `*.yaml`, sorted, so adding a profile needs no code change.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|e| e.expect("directory entry").path())
        .collect();
    entries.sort();
    for p in entries {
        let meta = std::fs::symlink_metadata(&p)
            .unwrap_or_else(|e| panic!("cannot stat {}: {e}", p.display()));
        // A symlinked directory could loop or leave the tree: skip it.
        if meta.file_type().is_symlink() && p.is_dir() {
            println!(
                "cargo:warning=profiles: {} is a symlinked directory, skipped",
                p.display()
            );
        } else if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "yaml") {
            println!("cargo:rerun-if-changed={}", p.display());
            out.push(p);
        } else if p.extension().is_some_and(|x| x == "yml") {
            println!(
                "cargo:warning=profiles: {} is not loaded, rename it to .yaml",
                p.display()
            );
        }
    }
}

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root = manifest.join("../../profiles");
    let root = root
        .canonicalize()
        .unwrap_or_else(|e| panic!("cannot find {}: {e}", root.display()));
    let mut files = Vec::new();
    walk(&root, &mut files);
    let mut rel: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|p| {
            let r = p.strip_prefix(&root).expect("under profiles/");
            let r = r
                .components()
                .map(|c| c.as_os_str().to_str().expect("UTF-8 path"))
                .collect::<Vec<_>>()
                .join("/");
            (r, p)
        })
        .collect();
    rel.sort();
    let mut s = String::from(
        "/// `(path under profiles/, text)` of every profile shipped in the binary,\n/// sorted by path.\npub const EMBEDDED: &[(&str, &str)] = &[\n",
    );
    for (r, p) in rel {
        let _ = writeln!(
            s,
            "    ({r:?}, include_str!({:?})),",
            p.to_str().expect("UTF-8 path")
        );
    }
    s.push_str("];\n");
    let out =
        PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("embedded_profiles.rs");
    std::fs::write(&out, s).unwrap_or_else(|e| panic!("cannot write {}: {e}", out.display()));
}
