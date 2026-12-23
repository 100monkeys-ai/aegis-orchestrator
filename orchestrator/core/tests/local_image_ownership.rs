// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run uses only the unpushed images its own image.build states built
//! (aegis-architecture ITEM-287; DEC-174 CLAUSE-999 and CLAUSE-1003). A build
//! host's worker also takes other runs' steps from the shared queue, so a
//! ContainerRun or a service naming an image only this node's store holds (a
//! content address, an id or its prefix, or a run's own name) is admitted
//! only when the store's image carries this run's name
//! (`localhost/aegis-run/<run>/`). Anything else is refused before the
//! container starts; an image from a registry is never held to it.

use aegis_orchestrator_core::application::run_image_build::run_image_tag;
use aegis_orchestrator_core::domain::image_build::{
    admit_local_image, local_image_refusal, names_local_image, run_image_prefix, LocalImages,
};
use aegis_orchestrator_core::domain::workflow::StateName;

const BUILT_ID: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn run_a() -> uuid::Uuid {
    uuid::Uuid::parse_str("8c4e7f3a-1d2b-4c5e-9f6a-7b8c9d0e1f2a").unwrap()
}

fn run_b() -> uuid::Uuid {
    uuid::Uuid::parse_str("1b2c3d4e-5f60-4718-8293-a4b5c6d7e8f9").unwrap()
}

/// The tags run A's build left on `BUILT_ID` in this node's store.
fn built_by_a() -> Vec<String> {
    let state = StateName::new("PGBOUNCER_IMAGE").unwrap();
    vec![format!("{}:latest", run_image_tag(run_a(), &state))]
}

/// A store holding `BUILT_ID` with run A's tag, and nothing else.
struct Store;

#[async_trait::async_trait]
impl LocalImages for Store {
    async fn tags_of(&self, reference: &str) -> Result<Option<Vec<String>>, String> {
        Ok((reference == BUILT_ID || reference.starts_with("2222222222222")).then(built_by_a))
    }
}

#[test]
fn a_run_names_its_images_under_its_own_prefix() {
    let state = StateName::new("PGBOUNCER_IMAGE").unwrap();
    assert!(run_image_tag(run_a(), &state).starts_with(&run_image_prefix(run_a())));
    assert_eq!(
        run_image_prefix(run_a()),
        format!("localhost/aegis-run/{}/", run_a())
    );
}

#[test]
fn only_a_store_only_name_is_held_to_its_run() {
    assert!(names_local_image(BUILT_ID));
    assert!(names_local_image("222222222222"));
    assert!(names_local_image(&format!(
        "localhost/aegis-run/{}/pgbouncer-image",
        run_a()
    )));
    assert!(!names_local_image("postgres:17"));
    assert!(!names_local_image(&format!(
        "registry.example/aegis/pgbouncer@{BUILT_ID}"
    )));
    assert!(!names_local_image("docker.io/library/alpine@sha256:3333333333333333333333333333333333333333333333333333333333333333"));
}

#[test]
fn run_b_naming_run_as_unpushed_image_is_refused_and_run_a_is_admitted() {
    let tags = built_by_a();
    assert_eq!(local_image_refusal(BUILT_ID, run_a(), Some(&tags)), None);
    let refusal = local_image_refusal(BUILT_ID, run_b(), Some(&tags)).expect("run B is refused");
    assert!(refusal.contains("did not build"), "{refusal}");
    // Run A's own name for it is no way in for run B either.
    let by_name = format!("localhost/aegis-run/{}/pgbouncer-image", run_a());
    assert!(local_image_refusal(&by_name, run_b(), Some(&tags)).is_some());
    // An image no store holds is no image of the run's.
    assert!(local_image_refusal(BUILT_ID, run_a(), None).is_some());
    // A registry image is never held to the rule.
    assert_eq!(local_image_refusal("postgres:17", run_b(), None), None);
}

#[tokio::test]
async fn the_store_decides_and_with_no_store_a_local_image_is_refused() {
    assert_eq!(
        admit_local_image(Some(&Store), BUILT_ID, run_a()).await,
        Ok(())
    );
    assert!(admit_local_image(Some(&Store), BUILT_ID, run_b())
        .await
        .is_err());
    assert!(admit_local_image(Some(&Store), "222222222222", run_b())
        .await
        .is_err());
    assert!(admit_local_image(None, BUILT_ID, run_a()).await.is_err());
    assert_eq!(
        admit_local_image(None, "postgres:17", run_b()).await,
        Ok(())
    );
}
