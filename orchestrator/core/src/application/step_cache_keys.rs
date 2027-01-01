// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A step's cache key by the files of its run's tree (AEGIS ADR-050 E11)
//!
//! A cache entry never changes once saved, so a key must change with what
//! decides the entry's contents: a lockfile. A key says so with the template
//! `{{hash_files "apps/web/package-lock.json"}}`. The worker renders keys and
//! holds no files, so it writes the files' names into the key, between
//! `@files(` and `)@`, and this module puts their hash there.
//!
//! The hash is of each file as the run's start verified it against Carbon
//! Forge, never as a step has since left it in the run's volume.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use crate::domain::run_tree::{RunTreeError, RunTrees, NO_TREE_SERVICE};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::StepCache;

const OPEN: &str = "@files(";
/// The worker encodes an `@` in a file's name, so no name holds this.
const CLOSE: &str = ")@";

/// How much of the hash a key carries, in hexadecimal digits.
const HASH_LEN: usize = 16;

enum Part<'a> {
    Text(&'a str),
    Files(Vec<String>),
}

fn parts(key: &str) -> Result<Vec<Part<'_>>, String> {
    let mut parts = Vec::new();
    let mut rest = key;
    while let Some(at) = rest.find(OPEN) {
        parts.push(Part::Text(&rest[..at]));
        let after = &rest[at + OPEN.len()..];
        let end = after
            .find(CLOSE)
            .ok_or_else(|| format!("cache key '{key}' names files and does not end their names"))?;
        let files: Vec<String> = url::form_urlencoded::parse(&after.as_bytes()[..end])
            .filter(|(name, _)| name == "f")
            .map(|(_, file)| file.into_owned())
            .collect();
        if files.is_empty() {
            return Err(format!("cache key '{key}' hashes no file"));
        }
        parts.push(Part::Files(files));
        rest = &after[end + CLOSE.len()..];
    }
    parts.push(Part::Text(rest));
    Ok(parts)
}

/// `key` with each group of files replaced by the hash of their names and
/// digests, in the order named.
fn with_hashes(key: &str, digests: &BTreeMap<String, String>) -> Result<String, String> {
    let mut out = String::with_capacity(key.len());
    for part in parts(key)? {
        match part {
            Part::Text(text) => out.push_str(text),
            Part::Files(files) => {
                let mut hash = Sha256::new();
                for file in &files {
                    let digest = digests
                        .get(file)
                        .ok_or_else(|| format!("the run's tree holds no file '{file}'"))?;
                    hash.update(format!("{file}\0{digest}\n"));
                }
                let hex = format!("{:x}", hash.finalize());
                out.push_str(&hex[..HASH_LEN]);
            }
        }
    }
    Ok(out)
}

/// `cache` with every file its keys name replaced by its hash. A cache that
/// names none is answered as it is, and no tree is read for it. An error
/// says why the step has no cache: a cache never fails a step (E7 item 5).
pub async fn keyed_by_files(
    trees: Option<&dyn RunTrees>,
    tenant: &TenantId,
    run: uuid::Uuid,
    cache: &StepCache,
) -> Result<StepCache, String> {
    let mut files = BTreeSet::new();
    for key in std::iter::once(&cache.key).chain(cache.restore_keys.iter()) {
        for part in parts(key)? {
            if let Part::Files(named) = part {
                files.extend(named);
            }
        }
    }
    if files.is_empty() {
        return Ok(cache.clone());
    }
    let trees = trees.ok_or_else(|| NO_TREE_SERVICE.to_string())?;
    let files: Vec<String> = files.into_iter().collect();
    let digests = trees
        .file_digests(tenant, run, &files)
        .await
        .map_err(|e| match e {
            RunTreeError::Refused(sentence)
            | RunTreeError::Unavailable(sentence)
            | RunTreeError::Failed(sentence) => sentence,
        })?;
    Ok(StepCache {
        key: with_hashes(&cache.key, &digests)?,
        restore_keys: cache
            .restore_keys
            .iter()
            .map(|key| with_hashes(key, &digests))
            .collect::<Result<_, _>>()?,
        paths: cache.paths.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::execution::ExecutionId;
    use crate::domain::run_tree::{RunTree, RunTreeError};

    /// A run whose tree holds these files, by path and digest.
    struct Tree(BTreeMap<String, String>);

    impl Tree {
        fn of(files: &[(&str, &str)]) -> Self {
            Self(
                files
                    .iter()
                    .map(|(path, digest)| (path.to_string(), digest.to_string()))
                    .collect(),
            )
        }
    }

    #[async_trait::async_trait]
    impl RunTrees for Tree {
        async fn pin_lane(
            &self,
            _: &TenantId,
            _: Option<&str>,
            _: uuid::Uuid,
            _: &crate::domain::execution::ExecutionContexts,
            _: RunTree,
        ) -> Result<RunTree, RunTreeError> {
            unreachable!("a key pins no lane")
        }
        async fn materialize_for_run(
            &self,
            _: &TenantId,
            _: Option<&str>,
            _: uuid::Uuid,
            _: &crate::domain::execution::ExecutionContexts,
            _: Vec<RunTree>,
        ) -> Result<Vec<RunTree>, RunTreeError> {
            unreachable!("a key materializes no tree")
        }
        async fn mount_for_execution(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
            _: ExecutionId,
            _: &str,
            _: bool,
        ) -> Result<Option<crate::domain::volume::VolumeMount>, RunTreeError> {
            unreachable!("a key mounts no tree")
        }
        async fn file_digests(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
            paths: &[String],
        ) -> Result<BTreeMap<String, String>, RunTreeError> {
            Ok(self
                .0
                .iter()
                .filter(|(path, _)| paths.contains(path))
                .map(|(path, digest)| (path.clone(), digest.clone()))
                .collect())
        }
        fn release_execution(&self, _: ExecutionId) {}
    }

    /// As the worker writes `npm-{{hash_files "apps/web/package-lock.json"}}`.
    const LOCK: &str = "npm-@files(f=apps%2Fweb%2Fpackage-lock.json)@";

    fn cache(key: &str) -> StepCache {
        StepCache {
            key: key.to_string(),
            restore_keys: vec!["npm-".to_string()],
            paths: vec!["/root/.npm".to_string()],
        }
    }

    async fn key_in(tree: &Tree, key: &str) -> Result<String, String> {
        let tenant = TenantId::new("u-alice").unwrap();
        keyed_by_files(Some(tree), &tenant, uuid::Uuid::new_v4(), &cache(key))
            .await
            .map(|cache| cache.key)
    }

    #[tokio::test]
    async fn a_key_changes_with_its_lockfile_and_with_nothing_else() {
        let before = Tree::of(&[("apps/web/package-lock.json", "aa"), ("README.md", "11")]);
        let readme = Tree::of(&[("apps/web/package-lock.json", "aa"), ("README.md", "22")]);
        let locked = Tree::of(&[("apps/web/package-lock.json", "bb"), ("README.md", "11")]);
        let key = key_in(&before, LOCK).await.unwrap();
        assert_eq!(key_in(&readme, LOCK).await.unwrap(), key);
        assert_ne!(key_in(&locked, LOCK).await.unwrap(), key);

        let hash = key.strip_prefix("npm-").expect("the key's own text stays");
        assert_eq!(hash.len(), HASH_LEN);
        assert!(crate::domain::workflow::is_step_file_name(
            &key,
            crate::application::step_files::MAX_CACHE_KEY_LEN
        ));
    }

    #[tokio::test]
    async fn several_files_make_one_hash_and_a_file_of_any_name_is_read() {
        let tree = Tree::of(&[("a/Cargo.lock", "aa"), ("b c/@x)&y.lock", "bb")]);
        let both = "cargo-@files(f=a%2FCargo.lock&f=b%20c%2F%40x)%26y.lock)@-v1";
        let key = key_in(&tree, both).await.unwrap();
        assert!(key.starts_with("cargo-") && key.ends_with("-v1"), "{key}");
        assert_eq!(key.len(), "cargo-".len() + HASH_LEN + "-v1".len());
        let one = key_in(&tree, "cargo-@files(f=a%2FCargo.lock)@-v1").await;
        assert_ne!(one.unwrap(), key);
    }

    #[tokio::test]
    async fn a_file_the_tree_does_not_hold_gives_no_cache_and_says_so() {
        let refusal = key_in(&Tree::of(&[]), LOCK).await.unwrap_err();
        assert!(refusal.contains("apps/web/package-lock.json"), "{refusal}");
        assert!(key_in(&Tree::of(&[]), "npm-@files()@").await.is_err());
        assert!(key_in(&Tree::of(&[]), "npm-@files(f=a").await.is_err());
    }

    #[tokio::test]
    async fn a_key_that_names_no_file_needs_no_tree() {
        let tenant = TenantId::new("u-alice").unwrap();
        let run = uuid::Uuid::new_v4();
        let plain = cache("npm-abc");
        assert_eq!(
            keyed_by_files(None, &tenant, run, &plain).await,
            Ok(plain.clone())
        );
        assert!(keyed_by_files(None, &tenant, run, &cache(LOCK))
            .await
            .is_err());
    }
}
