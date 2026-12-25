// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `pipeline.yml` says which digest it published for a commit, in the names
//! of two artifacts, so that a deploy from Carbon names a cut and runs that
//! digest (zaru ITEM-2018). Carbon Forge reads the names:
//! `published-image.<image>.sha256-<64 hex digits>`, in the run that
//! `published-image.commit-<commit>` finds.

use serde_yaml::Value;
use std::path::Path;

fn publish_steps() -> Vec<Value> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/pipeline.yml");
    let workflow: Value = serde_yaml::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    workflow["jobs"]["build-deploy"]["steps"]
        .as_sequence()
        .expect("the publish job has steps")
        .clone()
}

/// The steps that upload an artifact Carbon Forge reads, by position.
fn records(steps: &[Value]) -> Vec<(usize, &str)> {
    steps
        .iter()
        .enumerate()
        .filter_map(|(at, step)| Some((at, step["with"]["name"].as_str()?)))
        .filter(|(_, name)| name.starts_with("published-image."))
        .collect()
}

#[test]
fn the_images_digest_and_its_commit_are_recorded_after_its_push() {
    let steps = publish_steps();
    let records = records(&steps);
    let names: Vec<&str> = records.iter().map(|(_, name)| *name).collect();
    assert_eq!(
        names,
        [
            "published-image.aegis-runtime.sha256-${{ steps.push-runtime.outputs.hex }}",
            "published-image.commit-${{ github.sha }}",
        ]
    );
    let pushed = steps
        .iter()
        .position(|step| step["id"].as_str() == Some("push-runtime"))
        .expect("no step has the id push-runtime");
    for (at, name) in records {
        assert!(pushed < at, "{name} is recorded before the push");
        assert!(
            steps[at]["uses"]
                .as_str()
                .unwrap()
                .starts_with("actions/upload-artifact@"),
            "{name} is not uploaded"
        );
    }
}

/// The digest is the one the registry was given, not the local image's id.
#[test]
fn the_runtime_images_digest_comes_from_its_push() {
    let steps = publish_steps();
    let push = steps
        .iter()
        .find(|step| step["id"].as_str() == Some("push-runtime"))
        .expect("no step has the id push-runtime");
    assert!(push["run"].as_str().unwrap().contains("--digestfile"));
}
