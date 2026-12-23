// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `vendor/seal-protocol` is a landed seal-protocol trunk revision, byte for
//! byte: `SOURCE` names the revision, and `MANIFEST` lists every vendored
//! file with its SHA-256. A file changed, added or removed here fails this
//! test; a new revision is vendored whole, with its manifest.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

fn vendor() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/seal-protocol")
}

fn files(dir: &Path, root: &Path, out: &mut BTreeMap<String, String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files(&path, root, out);
        } else {
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let digest = Sha256::digest(std::fs::read(&path).unwrap());
            out.insert(
                relative,
                digest.iter().map(|b| format!("{b:02x}")).collect(),
            );
        }
    }
}

#[test]
fn the_vendored_seal_protocol_is_the_revision_its_manifest_names() {
    let root = vendor();
    let source = std::fs::read_to_string(root.join("SOURCE")).expect("vendor/seal-protocol/SOURCE");
    assert!(
        source.contains("tree: aegis-architecture/repos/seal-protocol")
            && source.contains("revision: "),
        "SOURCE names no seal-protocol revision:\n{source}"
    );
    let manifest: BTreeMap<String, String> = std::fs::read_to_string(root.join("MANIFEST"))
        .expect("vendor/seal-protocol/MANIFEST")
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let (digest, path) = line
                .split_once("  ")
                .expect("MANIFEST lines are `<sha256>  <path>`");
            (path.to_string(), digest.to_string())
        })
        .collect();
    let mut present = BTreeMap::new();
    files(&root, &root, &mut present);
    present.remove("SOURCE");
    present.remove("MANIFEST");
    assert_eq!(
        present, manifest,
        "vendor/seal-protocol differs from its MANIFEST"
    );
}
