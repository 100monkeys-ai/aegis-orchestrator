// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

//! A step's dependency cache and its run artifacts (AEGIS ADR-050, Update of
//! 2026-12-21, E7 and E8).
//!
//! Both are paths read out of a step's stopped container and kept for its
//! tenant beyond the run. A cache entry is restored into a later step's
//! container before it starts, at the paths that step names itself. Each kept path is one archive in a tenant's
//! persistent AEGIS volume (`ci-cache` or `run-artifacts`), and an index in
//! PostgreSQL says what is kept where. A run saves its cache in its own pool
//! and restores from that and the trusted one (E10). A cache never fails a
//! step, and an
//! artifact that cannot be kept never does either.

use crate::application::work_dir::{remove_left, WorkDir};
use crate::domain::cache_pool::{CachePool, CachePools};
use crate::domain::runtime::{CollectRequest, CollectedArchive, RestoreArchive};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{artifact_days, is_step_file_name, StepArtifacts, StepCache};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::time::{Duration, Instant};
use tracing::{info, warn};

/// The longest rendered cache key (E7 item 1).
pub const MAX_CACHE_KEY_LEN: usize = 512;

/// The volume a tenant's cache entries are kept in (E7 item 6).
pub const CACHE_VOLUME: &str = "ci-cache";

/// The volume a tenant's run artifacts are kept in (E8 item 3).
pub const ARTIFACTS_VOLUME: &str = "run-artifacts";

/// How long a step's cache may take once its command has ended: to be read out
/// of the container, to be stored, and to have older entries make room for it.
/// The step's result and its server wait for that, so a cache that takes longer
/// is not saved (E7 item 5). The temporal worker holds a state open for the
/// three and what ending a save takes (`CACHE_MINUTES` in its step-time.ts):
/// change them together.
pub const CACHE_READ_WITHIN: Duration = Duration::from_secs(5 * 60);
pub const CACHE_STORED_WITHIN: Duration = Duration::from_secs(10 * 60);
pub const CACHE_EVICTED_WITHIN: Duration = Duration::from_secs(2 * 60);

/// The directory of a tenant's `ci-cache` volume that holds each entry's own.
const ENTRIES: &str = "entries";

/// How old the files of a cache entry that no row names must be to be taken for
/// those of a save whose process died: far older than any save that still goes
/// on, on this node or another.
const LEFT_BY_A_SAVE_AFTER_HOURS: i64 = 24;

/// The node's limits on a tenant's cache (E7 item 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheLimits {
    pub max_bytes_per_tenant: u64,
    pub evict_after_days: u32,
}

impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            max_bytes_per_tenant: 10 * 1024 * 1024 * 1024,
            evict_after_days: 7,
        }
    }
}

/// One kept path: where it was in the container and its archive's name in
/// the entry's directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptPath {
    pub path: String,
    pub file: String,
}

/// A cache entry, as the index holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    pub tenant_id: TenantId,
    /// The pool of the run that saved it (E10).
    pub pool: CachePool,
    pub key: String,
    /// The entry's directory in the tenant's `ci-cache` volume.
    pub location: String,
    pub paths: Vec<KeptPath>,
    pub size_bytes: u64,
    pub saved_at: DateTime<Utc>,
    pub last_used_at: DateTime<Utc>,
}

/// A run artifact, as the index holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunArtifact {
    #[serde(skip)]
    pub tenant_id: TenantId,
    pub execution_id: uuid::Uuid,
    pub state_name: String,
    pub step_name: String,
    pub name: String,
    #[serde(skip)]
    pub location: String,
    #[serde(skip)]
    pub paths: Vec<KeptPath>,
    pub size_bytes: u64,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// What is kept where.
#[async_trait::async_trait]
pub trait StepFileIndex: Send + Sync {
    /// The entry of `pool` with exactly `key`.
    async fn cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        key: &str,
    ) -> Result<Option<CacheEntry>, String>;
    /// The most recently saved entry of `pool` whose key starts with `prefix`.
    async fn newest_cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        prefix: &str,
    ) -> Result<Option<CacheEntry>, String>;
    /// Add `entry`; false when its pool already has one with its key.
    async fn add_cache_entry(&self, entry: &CacheEntry) -> Result<bool, String>;
    /// Mark the entry restored now.
    async fn touch_cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        key: &str,
    ) -> Result<(), String>;
    /// Every entry of `tenant`, whatever its pool, least recently used first.
    async fn cache_entries(&self, tenant: &TenantId) -> Result<Vec<CacheEntry>, String>;
    /// The tenants that hold any entry.
    async fn cache_tenants(&self) -> Result<Vec<TenantId>, String>;
    async fn remove_cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        key: &str,
    ) -> Result<(), String>;

    /// Add `artifact` in place of its run's one of the same name, and answer
    /// where that one's files are.
    async fn add_artifact(&self, artifact: &RunArtifact) -> Result<Option<String>, String>;
    async fn artifacts(
        &self,
        tenant: &TenantId,
        execution_id: uuid::Uuid,
    ) -> Result<Vec<RunArtifact>, String>;
    /// Every artifact past its expiry at `now`.
    async fn expired_artifacts(&self, now: DateTime<Utc>) -> Result<Vec<RunArtifact>, String>;
    async fn remove_artifact(
        &self,
        tenant: &TenantId,
        execution_id: uuid::Uuid,
        name: &str,
    ) -> Result<(), String>;
}

/// Where kept archives are written and read: a tenant's named persistent
/// volume.
#[async_trait::async_trait]
pub trait StepFileStore: Send + Sync {
    /// Copy `local` to `rel` in `tenant`'s `volume`. After `until`, if it is
    /// given, nothing more is sent and the copy fails. It is not dropped then:
    /// what the storage took would belong to no file and never be removed.
    async fn put(
        &self,
        tenant: &TenantId,
        volume: &str,
        rel: &str,
        local: &Path,
        until: Option<Instant>,
    ) -> Result<u64, String>;
    /// Copy `rel` of `tenant`'s `volume` to `local`.
    async fn get(
        &self,
        tenant: &TenantId,
        volume: &str,
        rel: &str,
        local: &Path,
    ) -> Result<(), String>;
    /// Remove the directory `rel` of `tenant`'s `volume`, and all in it.
    async fn remove(&self, tenant: &TenantId, volume: &str, rel: &str) -> Result<(), String>;
    /// The names of the directories in `rel` of `tenant`'s `volume` that were
    /// last changed before `before`; none when `rel` is not there.
    async fn unchanged_since(
        &self,
        tenant: &TenantId,
        volume: &str,
        rel: &str,
        before: DateTime<Utc>,
    ) -> Result<Vec<String>, String>;
}

/// A step's plan: what is put into its container and what is read out.
pub struct StepFilePlan {
    /// Archives restored before the step starts. Each is there until a
    /// container was given it; [`StepFilesUseCase::restore_again`] fetches them
    /// for the next one.
    pub restore: Vec<RestoreArchive>,
    /// Paths read out of the stopped container.
    pub collect: Vec<CollectRequest>,
    /// The cache key restored, if any.
    pub restored_key: Option<String>,
    /// What the step's log is told: each path of the entry found that was
    /// not restored, and why (E7 item 3).
    pub notes: Vec<String>,
    /// The entry restored, with its tenant and the paths the step names.
    restored: Option<(TenantId, CacheEntry, Vec<String>)>,
    cache_save: Option<(usize, CachePool, String)>,
    artifacts: Option<(usize, StepArtifacts)>,
    work: WorkDir,
}

impl StepFilePlan {
    /// Remove the archives fetched for a container: none is started now.
    pub(crate) async fn remove_restored(&self) {
        for archive in &self.restore {
            if let Err(e) = tokio::fs::remove_file(&archive.tar).await {
                warn!(error = %e, "a fetched cache archive was not removed");
            }
        }
    }
}

/// What became of a step's cache and artifacts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepFileOutcome {
    pub restored_key: Option<String>,
    pub cache_saved: bool,
    pub artifacts_kept: bool,
}

/// The step a plan is for.
pub struct StepIdentity<'a> {
    pub tenant: &'a TenantId,
    pub execution_id: uuid::Uuid,
    pub state_name: &'a str,
    pub step_name: &'a str,
}

/// Plans a step's cache and artifacts and keeps what it leaves.
pub struct StepFilesUseCase {
    store: Arc<dyn StepFileStore>,
    index: Arc<dyn StepFileIndex>,
    pools: Arc<dyn CachePools>,
    limits: CacheLimits,
}

impl StepFilesUseCase {
    pub fn new(
        store: Arc<dyn StepFileStore>,
        index: Arc<dyn StepFileIndex>,
        pools: Arc<dyn CachePools>,
        limits: CacheLimits,
    ) -> Self {
        Self {
            store,
            index,
            pools,
            limits,
        }
    }

    /// The step's plan. A rendered key that is not 1 to 512 characters of
    /// `[A-Za-z0-9._-]` is refused (E7 item 1); every other trouble restores
    /// nothing and is logged (E7 item 5).
    pub async fn plan(
        &self,
        step: &StepIdentity<'_>,
        cache: Option<&StepCache>,
        artifacts: Option<&StepArtifacts>,
    ) -> Result<StepFilePlan, String> {
        if let Some(cache) = cache {
            for key in std::iter::once(&cache.key).chain(cache.restore_keys.iter()) {
                if !is_step_file_name(key, MAX_CACHE_KEY_LEN) {
                    return Err(format!(
                        "cache key '{key}' of step {} is not 1 to 512 characters of letters, digits, '.', '_' and '-'",
                        step.step_name
                    ));
                }
            }
        }
        if let Some(artifacts) = artifacts {
            artifact_days(artifacts.expire_in.as_deref())?;
        }
        let work = WorkDir::new("aegis-step-files-")?;
        let mut plan = StepFilePlan {
            restore: Vec::new(),
            collect: Vec::new(),
            restored_key: None,
            notes: Vec::new(),
            restored: None,
            cache_save: None,
            artifacts: None,
            work,
        };
        // A run that cannot be read has no pool, so its step has no cache.
        let pool = match cache {
            None => None,
            Some(_) => match self.pools.pool_of(step.tenant, step.execution_id).await {
                Ok(pool) => Some(pool),
                Err(e) => {
                    warn!(step = %step.step_name, error = %e, "a step's run could not be read; the step runs without its cache");
                    None
                }
            },
        };
        if let (Some(cache), Some(pool)) = (cache, pool) {
            let readable = pool.read_from();
            let exact = self.exact(step.tenant, &readable, &cache.key).await;
            let found = match &exact {
                Ok(Some(entry)) => Some(entry.clone()),
                Ok(None) => {
                    self.newest_for_restore_keys(step.tenant, &readable, &cache.restore_keys)
                        .await
                }
                Err(e) => {
                    warn!(step = %step.step_name, error = %e, "the cache index could not be read; the step runs without its cache");
                    None
                }
            };
            if let Some(entry) = found {
                match self
                    .fetch(step.tenant, &entry, &cache.paths, plan.work.path())
                    .await
                {
                    Ok((restore, notes)) => {
                        for note in &notes {
                            warn!(step = %step.step_name, key = %entry.key, note = %note, "a path of a cache entry is not restored");
                        }
                        // An entry that puts nothing back is not restored.
                        if !restore.is_empty() {
                            plan.restored_key = Some(entry.key.clone());
                            plan.restored = Some((step.tenant.clone(), entry, cache.paths.clone()));
                        }
                        plan.restore = restore;
                        plan.notes = notes;
                    }
                    Err(e) => {
                        warn!(step = %step.step_name, key = %entry.key, error = %e, "a cache entry could not be read; the step runs without it")
                    }
                }
            }
            // An entry never changes once saved (E7 item 4), and it is saved
            // in the run's own pool alone (E10).
            if matches!(exact, Ok(None)) {
                let own = pool.own().clone();
                plan.cache_save = Some((plan.collect.len(), own, cache.key.clone()));
                plan.collect.push(CollectRequest {
                    paths: cache.paths.clone(),
                    into: plan.work.path().join("cache"),
                    only_on_success: true,
                });
            }
        }
        if let Some(artifacts) = artifacts {
            plan.artifacts = Some((plan.collect.len(), artifacts.clone()));
            plan.collect.push(CollectRequest {
                paths: artifacts.paths.clone(),
                into: plan.work.path().join("artifacts"),
                only_on_success: false,
            });
        }
        Ok(plan)
    }

    /// The archives of `plan`'s cache entry for one more container of its
    /// step: those of the container before are gone. An entry that was evicted
    /// meanwhile restores nothing, as one that cannot be read (E7 item 5).
    pub async fn restore_again(&self, plan: &StepFilePlan) -> Vec<RestoreArchive> {
        let Some((tenant, entry, named)) = &plan.restored else {
            return Vec::new();
        };
        match self.fetch(tenant, entry, named, plan.work.path()).await {
            Ok((restore, _)) => restore,
            Err(e) => {
                warn!(key = %entry.key, error = %e, "a cache entry could not be read again; the step runs again without it");
                Vec::new()
            }
        }
    }

    /// The entry with exactly `key` in the first of `pools` that has one.
    async fn exact(
        &self,
        tenant: &TenantId,
        pools: &[CachePool],
        key: &str,
    ) -> Result<Option<CacheEntry>, String> {
        for pool in pools {
            if let Some(entry) = self.index.cache_entry(tenant, pool, key).await? {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    async fn newest_for_restore_keys(
        &self,
        tenant: &TenantId,
        pools: &[CachePool],
        prefixes: &[String],
    ) -> Option<CacheEntry> {
        for prefix in prefixes {
            for pool in pools {
                match self.index.newest_cache_entry(tenant, pool, prefix).await {
                    Ok(Some(entry)) => return Some(entry),
                    Ok(None) => {}
                    Err(e) => {
                        warn!(error = %e, "the cache index could not be read; the step runs without its cache");
                        return None;
                    }
                }
            }
        }
        None
    }

    /// The archives of `entry` that go into a step whose cache names `named`,
    /// and what the step's log is told of the others. A path of the entry is
    /// put back only when the step names it too (E7 item 3), at the place the
    /// step's own name gives, and only from an archive whose every entry lies
    /// under that path's name. An entry is counted as used when it puts
    /// something back.
    async fn fetch(
        &self,
        tenant: &TenantId,
        entry: &CacheEntry,
        named: &[String],
        work: &Path,
    ) -> Result<(Vec<RestoreArchive>, Vec<String>), String> {
        let dir = work.join("restore");
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        let mut restore = Vec::new();
        let mut notes = Vec::new();
        for kept in &entry.paths {
            let Some(path) = named.iter().find(|path| same_path(path, &kept.path)) else {
                notes.push(format!(
                    "[aegis] The cache entry '{}' holds '{}', which this step's cache does not name, so that path was not restored.",
                    entry.key, kept.path
                ));
                continue;
            };
            let local = dir.join(&kept.file);
            let place = format!("{}/{}", entry.location, kept.file);
            if let Err(e) = self.store.get(tenant, CACHE_VOLUME, &place, &local).await {
                // The step runs without the entry, so what was fetched of it
                // would lie there unused until the step ends.
                let _ = tokio::fs::remove_dir_all(&dir).await;
                return Err(e);
            }
            let (archive, name) = (local.clone(), base_of(path).to_string());
            let held = tokio::task::spawn_blocking(move || holds_only(&archive, &name))
                .await
                .map_err(|e| e.to_string())?;
            if let Err(why) = held {
                let _ = tokio::fs::remove_file(&local).await;
                notes.push(format!(
                    "[aegis] The cache entry '{}' holds an archive for '{}' that is not of that path alone ({why}), so that path was not restored.",
                    entry.key, kept.path
                ));
                continue;
            }
            restore.push(RestoreArchive {
                parent: parent_of(path),
                tar: local,
            });
        }
        if restore.is_empty() {
            return Ok((restore, notes));
        }
        if let Err(e) = self
            .index
            .touch_cache_entry(tenant, &entry.pool, &entry.key)
            .await
        {
            warn!(key = %entry.key, error = %e, "a restored cache entry's use was not recorded");
        }
        Ok((restore, notes))
    }

    /// Keep what the step left, as its plan says; nothing here fails it.
    pub async fn keep(
        &self,
        step: &StepIdentity<'_>,
        plan: StepFilePlan,
        collected: &[Vec<CollectedArchive>],
    ) -> StepFileOutcome {
        let mut outcome = StepFileOutcome {
            restored_key: plan.restored_key.clone(),
            ..Default::default()
        };
        if let Some((index, pool, key)) = &plan.cache_save {
            let archives = collected.get(*index).map(Vec::as_slice).unwrap_or_default();
            if !archives.is_empty() {
                match self.save_cache(step.tenant, pool, key, archives).await {
                    Ok(saved) => outcome.cache_saved = saved,
                    Err(e) => {
                        warn!(step = %step.step_name, key = %key, error = %e, "a step's cache was not saved")
                    }
                }
            }
        }
        if let Some((index, artifacts)) = &plan.artifacts {
            let archives = collected.get(*index).map(Vec::as_slice).unwrap_or_default();
            if archives.is_empty() {
                warn!(step = %step.step_name, artifact = %artifacts.name, "none of an artifact's paths exists; nothing is kept");
            } else {
                match self.keep_artifact(step, artifacts, archives).await {
                    Ok(()) => outcome.artifacts_kept = true,
                    Err(e) => {
                        warn!(step = %step.step_name, artifact = %artifacts.name, error = %e, "a step's artifact was not kept")
                    }
                }
            }
        }
        drop(plan.work);
        outcome
    }

    async fn put_all(
        &self,
        tenant: &TenantId,
        volume: &str,
        location: &str,
        archives: &[CollectedArchive],
        until: Option<Instant>,
    ) -> Result<(Vec<KeptPath>, u64), String> {
        let mut kept = Vec::new();
        let mut size = 0;
        for (index, archive) in archives.iter().enumerate() {
            let file = format!("{index}.tar");
            size += self
                .store
                .put(
                    tenant,
                    volume,
                    &format!("{location}/{file}"),
                    &archive.tar,
                    until,
                )
                .await?;
            kept.push(KeptPath {
                path: archive.path.clone(),
                file,
            });
        }
        Ok((kept, size))
    }

    async fn save_cache(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        key: &str,
        archives: &[CollectedArchive],
    ) -> Result<bool, String> {
        // Each save has its own directory, so two saves of one key never
        // write the same files; the index keeps the first (E7 item 4).
        let location = format!("{ENTRIES}/{}", uuid::Uuid::new_v4());
        let began = Instant::now();
        let until = Some(began + CACHE_STORED_WITHIN);
        let written = self
            .put_all(tenant, CACHE_VOLUME, &location, archives, until)
            .await;
        let (paths, size_bytes) = match written {
            Ok(written) => written,
            Err(e) => {
                let _ = self.store.remove(tenant, CACHE_VOLUME, &location).await;
                return Err(e);
            }
        };
        let now = Utc::now();
        let entry = CacheEntry {
            tenant_id: tenant.clone(),
            pool: pool.clone(),
            key: key.to_string(),
            location: location.clone(),
            paths,
            size_bytes,
            saved_at: now,
            last_used_at: now,
        };
        let added = self.index.add_cache_entry(&entry).await;
        if !matches!(added, Ok(true)) {
            let _ = self.store.remove(tenant, CACHE_VOLUME, &location).await;
            return added;
        }
        let seconds = began.elapsed().as_secs();
        info!(tenant = %tenant, key = %key, size_bytes, seconds, "a cache entry is saved");
        // An eviction that is cut short leaves its entries to the next one.
        let evicted = tokio::time::timeout(CACHE_EVICTED_WITHIN, self.evict(tenant, now)).await;
        if evicted.is_err() {
            warn!(tenant = %tenant, "evicting cache entries took too long; the next save or sweep goes on with it");
        }
        Ok(true)
    }

    async fn keep_artifact(
        &self,
        step: &StepIdentity<'_>,
        artifacts: &StepArtifacts,
        archives: &[CollectedArchive],
    ) -> Result<(), String> {
        let days = artifact_days(artifacts.expire_in.as_deref())?;
        // Each try has its own directory, so one that fails takes nothing
        // from the one before it.
        let location = format!(
            "{}/{}.{}",
            step.execution_id,
            artifacts.name,
            uuid::Uuid::new_v4()
        );
        let (paths, size_bytes) = match self
            .put_all(step.tenant, ARTIFACTS_VOLUME, &location, archives, None)
            .await
        {
            Ok(written) => written,
            Err(e) => {
                let _ = self
                    .store
                    .remove(step.tenant, ARTIFACTS_VOLUME, &location)
                    .await;
                return Err(e);
            }
        };
        let now = Utc::now();
        let added = self
            .index
            .add_artifact(&RunArtifact {
                tenant_id: step.tenant.clone(),
                execution_id: step.execution_id,
                state_name: step.state_name.to_string(),
                step_name: step.step_name.to_string(),
                name: artifacts.name.clone(),
                location: location.clone(),
                paths,
                size_bytes,
                created_at: now,
                expires_at: now + ChronoDuration::days(i64::from(days)),
            })
            .await;
        // The sweep goes by rows: files that no row names would stay.
        let without_a_row = match &added {
            Ok(replaced) => replaced.as_ref(),
            Err(_) => Some(&location),
        };
        if let Some(place) = without_a_row {
            if let Err(e) = self
                .store
                .remove(step.tenant, ARTIFACTS_VOLUME, place)
                .await
            {
                warn!(execution_id = %step.execution_id, artifact = %artifacts.name, place = %place, error = %e, "files of an artifact that no row names could not be removed");
            }
        }
        added?;
        info!(execution_id = %step.execution_id, artifact = %artifacts.name, size_bytes, "a run artifact is kept");
        Ok(())
    }

    /// Remove `tenant`'s entries unused for the limit's days, then the least
    /// recently used while the rest exceed its bytes (E7 item 7), those of
    /// each tree's trusted pool last (E10, E13 item 5).
    pub async fn evict(&self, tenant: &TenantId, now: DateTime<Utc>) -> usize {
        let mut entries = match self.index.cache_entries(tenant).await {
            Ok(entries) => entries,
            Err(e) => {
                warn!(tenant = %tenant, error = %e, "the cache could not be swept");
                return 0;
            }
        };
        // A stable sort: each part keeps its order, least recently used first.
        entries.sort_by_key(|e| e.pool.is_trusted());
        let cutoff = now - ChronoDuration::days(i64::from(self.limits.evict_after_days));
        let mut total: u64 = entries.iter().map(|e| e.size_bytes).sum();
        let mut removed = 0;
        for entry in entries {
            let stale = entry.last_used_at < cutoff;
            if !stale && total <= self.limits.max_bytes_per_tenant {
                continue;
            }
            // Files first, then the row: an entry whose files stay is found
            // again by the next pass.
            let gone = match self
                .store
                .remove(tenant, CACHE_VOLUME, &entry.location)
                .await
            {
                Ok(()) => {
                    self.index
                        .remove_cache_entry(tenant, &entry.pool, &entry.key)
                        .await
                }
                Err(e) => Err(e),
            };
            match gone {
                Ok(()) => {
                    total = total.saturating_sub(entry.size_bytes);
                    removed += 1;
                }
                Err(e) => {
                    warn!(tenant = %tenant, key = %entry.key, error = %e, "a cache entry could not be evicted")
                }
            }
        }
        removed
    }

    /// Remove the files of `tenant`'s cache that no row names: a save whose
    /// process died wrote them, and no eviction finds them.
    async fn remove_unnamed(&self, tenant: &TenantId, now: DateTime<Utc>) -> usize {
        let before = now - ChronoDuration::hours(LEFT_BY_A_SAVE_AFTER_HOURS);
        // The files first, then the rows: a save that ends in between has both.
        let old = self
            .store
            .unchanged_since(tenant, CACHE_VOLUME, ENTRIES, before)
            .await;
        let named = self.index.cache_entries(tenant).await;
        let (old, named) = match (old, named) {
            (Ok(old), Ok(named)) => (old, named),
            (Err(e), _) | (_, Err(e)) => {
                warn!(tenant = %tenant, error = %e, "cache files that no row names could not be looked for");
                return 0;
            }
        };
        let mut removed = 0;
        for name in old {
            let place = format!("{ENTRIES}/{name}");
            if named.iter().any(|entry| entry.location == place) {
                continue;
            }
            match self.store.remove(tenant, CACHE_VOLUME, &place).await {
                Ok(()) => removed += 1,
                Err(e) => {
                    warn!(tenant = %tenant, place = %place, error = %e, "cache files that no row names could not be removed")
                }
            }
        }
        removed
    }

    /// Have `duties` run [`Self::sweep`] at this node's start and then daily,
    /// and remove the working directories an earlier process left on this node.
    /// Counted from the start alone, a day would never be over on a node that
    /// starts again within each. Removing what is gone changes nothing, so
    /// every node may do it.
    pub fn sweep_daily(
        self: &Arc<Self>,
        duties: &mut crate::application::cluster::ClusterDutyRunner,
    ) {
        let files = self.clone();
        duties.register_node_duty(
            "step-files-sweep",
            crate::application::cluster::DutySchedule::every(std::time::Duration::from_secs(
                24 * 3600,
            )),
            move || {
                let files = files.clone();
                async move {
                    let (evicted, expired) = files.sweep(Utc::now()).await;
                    info!(evicted, expired, "step cache and run artifacts swept");
                    let removing =
                        tokio::task::spawn_blocking(|| remove_left(&std::env::temp_dir()));
                    if let Err(e) = removing.await {
                        warn!(error = %e, "left working directories were not removed");
                    }
                }
            },
        );
    }

    /// The daily sweep: every tenant's cache, then every expired artifact.
    pub async fn sweep(&self, now: DateTime<Utc>) -> (usize, usize) {
        let mut evicted = 0;
        match self.index.cache_tenants().await {
            Ok(tenants) => {
                for tenant in tenants {
                    evicted += self.evict(&tenant, now).await;
                    let unnamed = self.remove_unnamed(&tenant, now).await;
                    if unnamed > 0 {
                        info!(tenant = %tenant, unnamed, "removed the files of cache saves that were cut off");
                    }
                }
            }
            Err(e) => warn!(error = %e, "the cache's tenants could not be read"),
        }
        let mut expired = 0;
        match self.index.expired_artifacts(now).await {
            Ok(artifacts) => {
                for artifact in artifacts {
                    // Files first, then the row, so no row outlives its files.
                    if self
                        .store
                        .remove(&artifact.tenant_id, ARTIFACTS_VOLUME, &artifact.location)
                        .await
                        .is_ok()
                        && self
                            .index
                            .remove_artifact(
                                &artifact.tenant_id,
                                artifact.execution_id,
                                &artifact.name,
                            )
                            .await
                            .is_ok()
                    {
                        expired += 1;
                    }
                }
            }
            Err(e) => warn!(error = %e, "expired artifacts could not be read"),
        }
        (evicted, expired)
    }

    /// A run's artifacts, for its tenant (E8 item 4).
    pub async fn list_artifacts(
        &self,
        tenant: &TenantId,
        execution_id: uuid::Uuid,
    ) -> Result<Vec<RunArtifact>, String> {
        self.index.artifacts(tenant, execution_id).await
    }

    /// One artifact of a run, as a tar of its paths written to `out`, or
    /// None when the run's tenant holds none of that name (E8 item 4).
    pub async fn download_artifact(
        &self,
        tenant: &TenantId,
        execution_id: uuid::Uuid,
        name: &str,
        out: &Path,
    ) -> Result<Option<RunArtifact>, String> {
        let Some(artifact) = self
            .index
            .artifacts(tenant, execution_id)
            .await?
            .into_iter()
            .find(|a| a.name == name)
        else {
            return Ok(None);
        };
        let work = WorkDir::new("aegis-artifact-")?;
        let mut parts = Vec::new();
        for kept in &artifact.paths {
            let local = work.path().join(&kept.file);
            self.store
                .get(
                    tenant,
                    ARTIFACTS_VOLUME,
                    &format!("{}/{}", artifact.location, kept.file),
                    &local,
                )
                .await?;
            parts.push((kept.path.clone(), local));
        }
        let out = out.to_path_buf();
        tokio::task::spawn_blocking(move || concatenate(&parts, &out))
            .await
            .map_err(|e| e.to_string())??;
        Ok(Some(artifact))
    }
}

/// The directory a path's archive is put back in.
fn parent_of(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => trimmed[..i].to_string(),
    }
}

/// A path's own name: its last component, which is the top entry of the
/// archive read from it.
fn base_of(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(i) => &trimmed[i + 1..],
        None => trimmed,
    }
}

/// Whether two names of a path in a container are one: a '/' at the end
/// changes nothing.
fn same_path(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// Ok when `archive` holds an entry and each of its entries is `name` or lies
/// under it, as an archive read from a path of that name does. Put back at
/// the path's parent, such an archive writes at the path and below it, and
/// nowhere beside it. Otherwise the first reason why not.
fn holds_only(archive: &Path, name: &str) -> Result<(), String> {
    use std::path::Component;
    let file = std::fs::File::open(archive).map_err(|e| e.to_string())?;
    let mut reader = tar::Archive::new(file);
    let mut entries = 0usize;
    for entry in reader.entries().map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path().map_err(|e| e.to_string())?.into_owned();
        let mut parts = path
            .components()
            .filter(|part| !matches!(part, Component::CurDir));
        let top_is_the_name = matches!(
            parts.next(),
            Some(Component::Normal(top)) if top == std::ffi::OsStr::new(name)
        );
        if !top_is_the_name || !parts.all(|part| matches!(part, Component::Normal(_))) {
            return Err(format!("it holds '{}'", path.display()));
        }
        entries += 1;
    }
    if entries == 0 {
        return Err("it holds nothing".to_string());
    }
    Ok(())
}

/// One tar of every part, each part's entries under its path's parent, so the
/// download unpacks to the paths the step wrote.
fn concatenate(parts: &[(String, PathBuf)], out: &Path) -> Result<(), String> {
    let file = std::fs::File::create(out).map_err(|e| e.to_string())?;
    let mut builder = tar::Builder::new(file);
    for (path, local) in parts {
        let parent = parent_of(path);
        let prefix = parent.trim_start_matches('/');
        let mut archive = tar::Archive::new(std::fs::File::open(local).map_err(|e| e.to_string())?);
        for entry in archive.entries().map_err(|e| e.to_string())? {
            let mut entry = entry.map_err(|e| e.to_string())?;
            let inner = entry.path().map_err(|e| e.to_string())?.to_path_buf();
            let name = if prefix.is_empty() {
                inner
            } else {
                Path::new(prefix).join(inner)
            };
            let mut header = entry.header().clone();
            match header.entry_type() {
                tar::EntryType::Link => {
                    let target = entry
                        .link_name()
                        .map_err(|e| e.to_string())?
                        .map(|t| t.to_path_buf())
                        .unwrap_or_default();
                    let target = if prefix.is_empty() {
                        target
                    } else {
                        Path::new(prefix).join(target)
                    };
                    builder
                        .append_link(&mut header, &name, &target)
                        .map_err(|e| e.to_string())?;
                }
                tar::EntryType::Symlink => {
                    let target = entry
                        .link_name()
                        .map_err(|e| e.to_string())?
                        .map(|t| t.to_path_buf())
                        .unwrap_or_default();
                    builder
                        .append_link(&mut header, &name, &target)
                        .map_err(|e| e.to_string())?;
                }
                _ => builder
                    .append_data(&mut header, &name, &mut entry)
                    .map_err(|e| e.to_string())?,
            }
        }
    }
    builder.finish().map_err(|e| e.to_string())
}

/// [`StepFileIndex`] held in memory: a node with no database, and tests.
#[derive(Default)]
pub struct InMemoryStepFileIndex {
    cache: parking_lot::Mutex<Vec<CacheEntry>>,
    artifacts: parking_lot::Mutex<Vec<RunArtifact>>,
}

#[async_trait::async_trait]
impl StepFileIndex for InMemoryStepFileIndex {
    async fn cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        key: &str,
    ) -> Result<Option<CacheEntry>, String> {
        Ok(self
            .cache
            .lock()
            .iter()
            .find(|e| &e.tenant_id == tenant && &e.pool == pool && e.key == key)
            .cloned())
    }
    async fn newest_cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        prefix: &str,
    ) -> Result<Option<CacheEntry>, String> {
        Ok(self
            .cache
            .lock()
            .iter()
            .filter(|e| &e.tenant_id == tenant && &e.pool == pool && e.key.starts_with(prefix))
            .max_by_key(|e| e.saved_at)
            .cloned())
    }
    async fn add_cache_entry(&self, entry: &CacheEntry) -> Result<bool, String> {
        let mut cache = self.cache.lock();
        if cache
            .iter()
            .any(|e| e.tenant_id == entry.tenant_id && e.pool == entry.pool && e.key == entry.key)
        {
            return Ok(false);
        }
        cache.push(entry.clone());
        Ok(true)
    }
    async fn touch_cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        key: &str,
    ) -> Result<(), String> {
        if let Some(e) = self
            .cache
            .lock()
            .iter_mut()
            .find(|e| &e.tenant_id == tenant && &e.pool == pool && e.key == key)
        {
            e.last_used_at = Utc::now();
        }
        Ok(())
    }
    async fn cache_entries(&self, tenant: &TenantId) -> Result<Vec<CacheEntry>, String> {
        let mut entries: Vec<CacheEntry> = self
            .cache
            .lock()
            .iter()
            .filter(|e| &e.tenant_id == tenant)
            .cloned()
            .collect();
        entries.sort_by_key(|e| e.last_used_at);
        Ok(entries)
    }
    async fn cache_tenants(&self) -> Result<Vec<TenantId>, String> {
        let mut tenants: Vec<TenantId> = self
            .cache
            .lock()
            .iter()
            .map(|e| e.tenant_id.clone())
            .collect();
        tenants.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        tenants.dedup();
        Ok(tenants)
    }
    async fn remove_cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        key: &str,
    ) -> Result<(), String> {
        self.cache
            .lock()
            .retain(|e| !(&e.tenant_id == tenant && &e.pool == pool && e.key == key));
        Ok(())
    }
    async fn add_artifact(&self, artifact: &RunArtifact) -> Result<Option<String>, String> {
        let mut artifacts = self.artifacts.lock();
        let replaced = artifacts
            .iter()
            .position(|a| {
                a.tenant_id == artifact.tenant_id
                    && a.execution_id == artifact.execution_id
                    && a.name == artifact.name
            })
            .map(|at| artifacts.remove(at).location);
        artifacts.push(artifact.clone());
        Ok(replaced)
    }
    async fn artifacts(
        &self,
        tenant: &TenantId,
        execution_id: uuid::Uuid,
    ) -> Result<Vec<RunArtifact>, String> {
        Ok(self
            .artifacts
            .lock()
            .iter()
            .filter(|a| &a.tenant_id == tenant && a.execution_id == execution_id)
            .cloned()
            .collect())
    }
    async fn expired_artifacts(&self, now: DateTime<Utc>) -> Result<Vec<RunArtifact>, String> {
        Ok(self
            .artifacts
            .lock()
            .iter()
            .filter(|a| a.expires_at <= now)
            .cloned()
            .collect())
    }
    async fn remove_artifact(
        &self,
        tenant: &TenantId,
        execution_id: uuid::Uuid,
        name: &str,
    ) -> Result<(), String> {
        self.artifacts.lock().retain(|a| {
            !(&a.tenant_id == tenant && a.execution_id == execution_id && a.name == name)
        });
        Ok(())
    }
}

/// [`StepFileIndex`] in PostgreSQL (migrations 108 and 119).
pub struct PostgresStepFileIndex {
    pool: sqlx::PgPool,
}

impl PostgresStepFileIndex {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }
}

fn cache_entry_of(row: &sqlx::postgres::PgRow) -> Result<CacheEntry, String> {
    use sqlx::Row;
    let tenant: String = row.try_get("tenant_id").map_err(|e| e.to_string())?;
    let paths: serde_json::Value = row.try_get("paths").map_err(|e| e.to_string())?;
    let size: i64 = row.try_get("size_bytes").map_err(|e| e.to_string())?;
    let pool: String = row.try_get("pool").map_err(|e| e.to_string())?;
    Ok(CacheEntry {
        tenant_id: TenantId::new(tenant).map_err(|e| e.to_string())?,
        pool: CachePool::named(pool),
        key: row.try_get("key").map_err(|e| e.to_string())?,
        location: row.try_get("location").map_err(|e| e.to_string())?,
        paths: serde_json::from_value(paths).map_err(|e| e.to_string())?,
        size_bytes: size.max(0) as u64,
        saved_at: row.try_get("saved_at").map_err(|e| e.to_string())?,
        last_used_at: row.try_get("last_used_at").map_err(|e| e.to_string())?,
    })
}

fn artifact_of(row: &sqlx::postgres::PgRow) -> Result<RunArtifact, String> {
    use sqlx::Row;
    let tenant: String = row.try_get("tenant_id").map_err(|e| e.to_string())?;
    let paths: serde_json::Value = row.try_get("paths").map_err(|e| e.to_string())?;
    let size: i64 = row.try_get("size_bytes").map_err(|e| e.to_string())?;
    Ok(RunArtifact {
        tenant_id: TenantId::new(tenant).map_err(|e| e.to_string())?,
        execution_id: row.try_get("execution_id").map_err(|e| e.to_string())?,
        state_name: row.try_get("state_name").map_err(|e| e.to_string())?,
        step_name: row.try_get("step_name").map_err(|e| e.to_string())?,
        name: row.try_get("name").map_err(|e| e.to_string())?,
        location: row.try_get("location").map_err(|e| e.to_string())?,
        paths: serde_json::from_value(paths).map_err(|e| e.to_string())?,
        size_bytes: size.max(0) as u64,
        created_at: row.try_get("created_at").map_err(|e| e.to_string())?,
        expires_at: row.try_get("expires_at").map_err(|e| e.to_string())?,
    })
}

const CACHE_COLUMNS: &str =
    "tenant_id, pool, key, location, paths, size_bytes, saved_at, last_used_at";
const ARTIFACT_COLUMNS: &str =
    "tenant_id, execution_id, state_name, step_name, name, location, paths, size_bytes, created_at, expires_at";

#[async_trait::async_trait]
impl StepFileIndex for PostgresStepFileIndex {
    async fn cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        key: &str,
    ) -> Result<Option<CacheEntry>, String> {
        let row = sqlx::query(&format!(
            "SELECT {CACHE_COLUMNS} FROM ci_cache_entries WHERE tenant_id = $1 AND pool = $2 AND key = $3"
        ))
        .bind(tenant.as_str())
        .bind(pool.as_str())
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        row.as_ref().map(cache_entry_of).transpose()
    }
    async fn newest_cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        prefix: &str,
    ) -> Result<Option<CacheEntry>, String> {
        // `starts_with`, not LIKE: a key's '_' is not a wildcard.
        let row = sqlx::query(&format!(
            "SELECT {CACHE_COLUMNS} FROM ci_cache_entries WHERE tenant_id = $1 AND pool = $2 \
             AND starts_with(key, $3) ORDER BY saved_at DESC LIMIT 1"
        ))
        .bind(tenant.as_str())
        .bind(pool.as_str())
        .bind(prefix)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        row.as_ref().map(cache_entry_of).transpose()
    }
    async fn add_cache_entry(&self, entry: &CacheEntry) -> Result<bool, String> {
        let added = sqlx::query(
            "INSERT INTO ci_cache_entries (tenant_id, pool, key, location, paths, size_bytes, saved_at, last_used_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (tenant_id, pool, key) DO NOTHING",
        )
        .bind(entry.tenant_id.as_str())
        .bind(entry.pool.as_str())
        .bind(&entry.key)
        .bind(&entry.location)
        .bind(serde_json::to_value(&entry.paths).map_err(|e| e.to_string())?)
        .bind(i64::try_from(entry.size_bytes).unwrap_or(i64::MAX))
        .bind(entry.saved_at)
        .bind(entry.last_used_at)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(added.rows_affected() == 1)
    }
    async fn touch_cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        key: &str,
    ) -> Result<(), String> {
        sqlx::query(
            "UPDATE ci_cache_entries SET last_used_at = now() \
             WHERE tenant_id = $1 AND pool = $2 AND key = $3",
        )
        .bind(tenant.as_str())
        .bind(pool.as_str())
        .bind(key)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }
    async fn cache_entries(&self, tenant: &TenantId) -> Result<Vec<CacheEntry>, String> {
        let rows = sqlx::query(&format!(
            "SELECT {CACHE_COLUMNS} FROM ci_cache_entries WHERE tenant_id = $1 ORDER BY last_used_at"
        ))
        .bind(tenant.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        rows.iter().map(cache_entry_of).collect()
    }
    async fn cache_tenants(&self) -> Result<Vec<TenantId>, String> {
        use sqlx::Row;
        let rows =
            sqlx::query("SELECT DISTINCT tenant_id FROM ci_cache_entries ORDER BY tenant_id")
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        rows.iter()
            .map(|r| {
                let t: String = r.try_get("tenant_id").map_err(|e| e.to_string())?;
                TenantId::new(t).map_err(|e| e.to_string())
            })
            .collect()
    }
    async fn remove_cache_entry(
        &self,
        tenant: &TenantId,
        pool: &CachePool,
        key: &str,
    ) -> Result<(), String> {
        sqlx::query("DELETE FROM ci_cache_entries WHERE tenant_id = $1 AND pool = $2 AND key = $3")
            .bind(tenant.as_str())
            .bind(pool.as_str())
            .bind(key)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    async fn add_artifact(&self, artifact: &RunArtifact) -> Result<Option<String>, String> {
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        // Two tries of one artifact take turns, so that the later one is told
        // of the earlier one's files.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!(
                "aegis.run_artifacts/{}/{}/{}",
                artifact.tenant_id.as_str(),
                artifact.execution_id,
                artifact.name
            ))
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        let replaced: Option<String> = sqlx::query_scalar(
            "SELECT location FROM run_artifacts WHERE tenant_id = $1 AND execution_id = $2 AND name = $3",
        )
        .bind(artifact.tenant_id.as_str())
        .bind(artifact.execution_id)
        .bind(&artifact.name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        sqlx::query(
            "INSERT INTO run_artifacts (tenant_id, execution_id, state_name, step_name, name, location, paths, \
             size_bytes, created_at, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (tenant_id, execution_id, name) DO UPDATE SET state_name = EXCLUDED.state_name, \
             step_name = EXCLUDED.step_name, location = EXCLUDED.location, paths = EXCLUDED.paths, \
             size_bytes = EXCLUDED.size_bytes, created_at = EXCLUDED.created_at, expires_at = EXCLUDED.expires_at",
        )
        .bind(artifact.tenant_id.as_str())
        .bind(artifact.execution_id)
        .bind(&artifact.state_name)
        .bind(&artifact.step_name)
        .bind(&artifact.name)
        .bind(&artifact.location)
        .bind(serde_json::to_value(&artifact.paths).map_err(|e| e.to_string())?)
        .bind(i64::try_from(artifact.size_bytes).unwrap_or(i64::MAX))
        .bind(artifact.created_at)
        .bind(artifact.expires_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(replaced)
    }
    async fn artifacts(
        &self,
        tenant: &TenantId,
        execution_id: uuid::Uuid,
    ) -> Result<Vec<RunArtifact>, String> {
        let rows = sqlx::query(&format!(
            "SELECT {ARTIFACT_COLUMNS} FROM run_artifacts WHERE tenant_id = $1 AND execution_id = $2 ORDER BY name"
        ))
        .bind(tenant.as_str())
        .bind(execution_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        rows.iter().map(artifact_of).collect()
    }
    async fn expired_artifacts(&self, now: DateTime<Utc>) -> Result<Vec<RunArtifact>, String> {
        let rows = sqlx::query(&format!(
            "SELECT {ARTIFACT_COLUMNS} FROM run_artifacts WHERE expires_at <= $1 ORDER BY expires_at LIMIT 1000"
        ))
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        rows.iter().map(artifact_of).collect()
    }
    async fn remove_artifact(
        &self,
        tenant: &TenantId,
        execution_id: uuid::Uuid,
        name: &str,
    ) -> Result<(), String> {
        sqlx::query(
            "DELETE FROM run_artifacts WHERE tenant_id = $1 AND execution_id = $2 AND name = $3",
        )
        .bind(tenant.as_str())
        .bind(execution_id)
        .bind(name)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::cache_pool::RunPools;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    /// A store in a directory of this machine, by tenant and volume.
    struct DirStore {
        root: tempfile::TempDir,
        /// While set, nothing is written or read.
        fails: AtomicBool,
        /// While set, nothing is removed.
        refuses_removal: AtomicBool,
        /// While set, a removal is never answered.
        hangs_on_removal: AtomicBool,
        /// The volume of each put, and how long it was given.
        given: parking_lot::Mutex<Vec<(String, Option<Duration>)>>,
    }

    impl DirStore {
        fn new() -> Self {
            Self {
                root: tempfile::tempdir().unwrap(),
                fails: AtomicBool::new(false),
                refuses_removal: AtomicBool::new(false),
                hangs_on_removal: AtomicBool::new(false),
                given: parking_lot::Mutex::new(Vec::new()),
            }
        }
        /// How many files it holds, of every tenant and volume.
        fn files(&self) -> usize {
            fn count(dir: &Path) -> usize {
                std::fs::read_dir(dir)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .map(|path| if path.is_dir() { count(&path) } else { 1 })
                    .sum()
            }
            count(self.root.path())
        }
        fn at(&self, tenant: &TenantId, volume: &str, rel: &str) -> PathBuf {
            self.root
                .path()
                .join(tenant.as_str())
                .join(volume)
                .join(rel)
        }
    }

    #[async_trait::async_trait]
    impl StepFileStore for DirStore {
        async fn put(
            &self,
            tenant: &TenantId,
            volume: &str,
            rel: &str,
            local: &Path,
            until: Option<Instant>,
        ) -> Result<u64, String> {
            let given = until.map(|until| until.saturating_duration_since(Instant::now()));
            self.given.lock().push((volume.to_string(), given));
            if self.fails.load(SeqCst) {
                return Err("the store is down".to_string());
            }
            let to = self.at(tenant, volume, rel);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(local, &to).map_err(|e| e.to_string())
        }
        async fn get(
            &self,
            tenant: &TenantId,
            volume: &str,
            rel: &str,
            local: &Path,
        ) -> Result<(), String> {
            if self.fails.load(SeqCst) {
                return Err("the store is down".to_string());
            }
            std::fs::copy(self.at(tenant, volume, rel), local)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        async fn remove(&self, tenant: &TenantId, volume: &str, rel: &str) -> Result<(), String> {
            if self.hangs_on_removal.load(SeqCst) {
                std::future::pending::<()>().await;
            }
            if self.refuses_removal.load(SeqCst) {
                return Err("the store removes nothing".to_string());
            }
            let _ = std::fs::remove_dir_all(self.at(tenant, volume, rel));
            Ok(())
        }
        async fn unchanged_since(
            &self,
            tenant: &TenantId,
            volume: &str,
            rel: &str,
            before: DateTime<Utc>,
        ) -> Result<Vec<String>, String> {
            let Ok(entries) = std::fs::read_dir(self.at(tenant, volume, rel)) else {
                return Ok(Vec::new());
            };
            Ok(entries
                .map(|entry| entry.unwrap())
                .filter(|entry| {
                    let changed = entry.metadata().unwrap().modified().unwrap();
                    DateTime::<Utc>::from(changed) < before
                })
                .map(|entry| entry.file_name().into_string().unwrap())
                .collect())
        }
    }

    fn tenant() -> TenantId {
        TenantId::new("u-alice").unwrap()
    }

    fn npm(key: &str) -> StepCache {
        StepCache {
            key: key.to_string(),
            restore_keys: vec!["npm-".to_string()],
            paths: vec!["/root/.npm".to_string()],
        }
    }

    fn step<'a>(tenant: &'a TenantId, run: uuid::Uuid) -> StepIdentity<'a> {
        StepIdentity {
            tenant,
            execution_id: run,
            state_name: "TEST",
            step_name: "test",
        }
    }

    /// What a step would leave: a tar of `path` holding `name` = `content`,
    /// for each of the plan's requests that applies to `exit`.
    fn leave(plan: &StepFilePlan, exit: i32, content: &str) -> Vec<Vec<CollectedArchive>> {
        plan.collect
            .iter()
            .map(|request| {
                if request.only_on_success && exit != 0 {
                    return Vec::new();
                }
                std::fs::create_dir_all(&request.into).unwrap();
                request
                    .paths
                    .iter()
                    .enumerate()
                    .map(|(i, path)| {
                        let tar = request.into.join(format!("{i}.tar"));
                        let mut builder = tar::Builder::new(std::fs::File::create(&tar).unwrap());
                        let mut header = tar::Header::new_gnu();
                        header.set_size(content.len() as u64);
                        header.set_mode(0o644);
                        let base = path.rsplit('/').next().unwrap();
                        builder
                            .append_data(&mut header, format!("{base}/content"), content.as_bytes())
                            .unwrap();
                        builder.finish().unwrap();
                        CollectedArchive {
                            path: path.clone(),
                            tar,
                        }
                    })
                    .collect()
            })
            .collect()
    }

    fn content_of(archive: &Path) -> String {
        let mut a = tar::Archive::new(std::fs::File::open(archive).unwrap());
        let mut entry = a.entries().unwrap().next().unwrap().unwrap();
        let mut s = String::new();
        std::io::Read::read_to_string(&mut entry, &mut s).unwrap();
        s
    }

    /// The tree these tests' runs are of, as a token names it.
    const TREE: &str = "carbon-forge:instance:i:workspace:w:tree:t";

    /// Every run is a trusted one of [`TREE`].
    struct AllTrusted;

    #[async_trait::async_trait]
    impl CachePools for AllTrusted {
        async fn pool_of(&self, _: &TenantId, _: uuid::Uuid) -> anyhow::Result<RunPools> {
            Ok(RunPools::new(CachePool::trusted(TREE), None))
        }
    }

    fn use_case(store: Arc<DirStore>, index: Arc<InMemoryStepFileIndex>) -> StepFilesUseCase {
        StepFilesUseCase::new(store, index, Arc::new(AllTrusted), CacheLimits::default())
    }

    #[tokio::test]
    async fn a_saved_entry_is_restored_by_its_key_then_by_a_restore_keys_newest() {
        let store = Arc::new(DirStore::new());
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = use_case(store.clone(), index.clone());
        let t = tenant();
        let run = uuid::Uuid::new_v4();

        let first = files
            .plan(&step(&t, run), Some(&npm("npm-a")), None)
            .await
            .unwrap();
        assert!(first.restore.is_empty(), "a miss restores nothing");
        let left = leave(&first, 0, "one");
        let outcome = files.keep(&step(&t, run), first, &left).await;
        assert!(outcome.cache_saved);

        let again = files
            .plan(&step(&t, run), Some(&npm("npm-a")), None)
            .await
            .unwrap();
        assert_eq!(again.restored_key.as_deref(), Some("npm-a"));
        assert_eq!(again.restore.len(), 1);
        assert_eq!(again.restore[0].parent, "/root");
        assert_eq!(content_of(&again.restore[0].tar), "one");
        assert!(
            again.collect.is_empty(),
            "an entry never changes once saved"
        );

        // A newer entry under the restore key wins for a new key.
        let b = files
            .plan(&step(&t, run), Some(&npm("npm-b")), None)
            .await
            .unwrap();
        let left = leave(&b, 0, "two");
        files.keep(&step(&t, run), b, &left).await;
        let c = files
            .plan(&step(&t, run), Some(&npm("npm-c")), None)
            .await
            .unwrap();
        assert_eq!(c.restored_key.as_deref(), Some("npm-b"));
        assert_eq!(content_of(&c.restore[0].tar), "two");
        assert_eq!(c.collect.len(), 1, "npm-c is saved after the step");
    }

    #[tokio::test]
    async fn a_failed_step_saves_no_cache_and_another_tenant_restores_none() {
        let store = Arc::new(DirStore::new());
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = use_case(store, index);
        let t = tenant();
        let run = uuid::Uuid::new_v4();
        let plan = files
            .plan(&step(&t, run), Some(&npm("npm-a")), None)
            .await
            .unwrap();
        let left = leave(&plan, 1, "one");
        assert!(!files.keep(&step(&t, run), plan, &left).await.cache_saved);

        let ok = files
            .plan(&step(&t, run), Some(&npm("npm-a")), None)
            .await
            .unwrap();
        let left = leave(&ok, 0, "one");
        files.keep(&step(&t, run), ok, &left).await;
        let other = TenantId::new("u-bob").unwrap();
        let theirs = files
            .plan(&step(&other, run), Some(&npm("npm-a")), None)
            .await
            .unwrap();
        assert!(theirs.restored_key.is_none());
    }

    #[tokio::test]
    async fn a_store_that_fails_never_fails_the_step() {
        let store = Arc::new(DirStore::new());
        store.fails.store(true, SeqCst);
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = use_case(store, index.clone());
        let t = tenant();
        let run = uuid::Uuid::new_v4();
        index
            .add_cache_entry(&CacheEntry {
                tenant_id: t.clone(),
                pool: CachePool::trusted(TREE),
                key: "npm-a".into(),
                location: "entries/x".into(),
                paths: vec![KeptPath {
                    path: "/root/.npm".into(),
                    file: "0.tar".into(),
                }],
                size_bytes: 1,
                saved_at: Utc::now(),
                last_used_at: Utc::now(),
            })
            .await
            .unwrap();

        let plan = files
            .plan(
                &step(&t, run),
                Some(&npm("npm-a")),
                Some(&StepArtifacts {
                    name: "report".into(),
                    paths: vec!["/out/report".into()],
                    expire_in: None,
                }),
            )
            .await
            .expect("planned without its cache");
        assert!(plan.restore.is_empty());
        let left = leave(&plan, 0, "x");
        let outcome = files.keep(&step(&t, run), plan, &left).await;
        assert_eq!(outcome, StepFileOutcome::default());
    }

    /// ITEM-759: a step's result waits for its cache, so storing that has a
    /// limit. An artifact is the step's own and has none here.
    #[tokio::test(start_paused = true)]
    async fn a_cache_is_stored_within_a_limit_of_its_own() {
        let store = Arc::new(DirStore::new());
        let files = use_case(store.clone(), Arc::new(InMemoryStepFileIndex::default()));
        let t = tenant();
        let run = uuid::Uuid::new_v4();
        let report = StepArtifacts {
            name: "report".into(),
            paths: vec!["/out/report".into()],
            expire_in: None,
        };
        let plan = files
            .plan(&step(&t, run), Some(&npm("npm-a")), Some(&report))
            .await
            .unwrap();
        let left = leave(&plan, 0, "one");
        let outcome = files.keep(&step(&t, run), plan, &left).await;
        assert!(outcome.cache_saved && outcome.artifacts_kept);
        assert_eq!(
            *store.given.lock(),
            [
                (CACHE_VOLUME.to_string(), Some(CACHE_STORED_WITHIN)),
                (ARTIFACTS_VOLUME.to_string(), None),
            ]
        );
    }

    /// ITEM-759: what an eviction leaves, the next one finds.
    #[tokio::test(start_paused = true)]
    async fn a_step_does_not_wait_for_an_eviction_that_hangs() {
        let store = Arc::new(DirStore::new());
        store.hangs_on_removal.store(true, SeqCst);
        let files = StepFilesUseCase::new(
            store,
            Arc::new(InMemoryStepFileIndex::default()),
            Arc::new(AllTrusted),
            CacheLimits {
                max_bytes_per_tenant: 0,
                evict_after_days: 7,
            },
        );
        let t = tenant();
        let run = uuid::Uuid::new_v4();
        let plan = files
            .plan(&step(&t, run), Some(&npm("npm-a")), None)
            .await
            .unwrap();
        let left = leave(&plan, 0, "one");
        let outcome = tokio::time::timeout(
            CACHE_EVICTED_WITHIN * 2,
            files.keep(&step(&t, run), plan, &left),
        )
        .await
        .expect("the step is answered");
        assert!(outcome.cache_saved);
    }

    #[tokio::test]
    async fn a_key_that_renders_outside_the_alphabet_is_refused() {
        let files = use_case(
            Arc::new(DirStore::new()),
            Arc::new(InMemoryStepFileIndex::default()),
        );
        let t = tenant();
        let error = files
            .plan(&step(&t, uuid::Uuid::new_v4()), Some(&npm("npm a/b")), None)
            .await
            .err()
            .expect("refused");
        assert_eq!(
            error,
            "cache key 'npm a/b' of step test is not 1 to 512 characters of letters, digits, '.', '_' and '-'"
        );
    }

    #[tokio::test]
    async fn eviction_removes_the_stale_then_the_least_recently_used_over_the_limit() {
        let store = Arc::new(DirStore::new());
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = StepFilesUseCase::new(
            store,
            index.clone(),
            Arc::new(AllTrusted),
            CacheLimits {
                max_bytes_per_tenant: 250,
                evict_after_days: 7,
            },
        );
        let t = tenant();
        let now = Utc::now();
        for (key, used_days_ago) in [("stale", 8), ("old", 3), ("mid", 2), ("new", 1)] {
            index
                .add_cache_entry(&CacheEntry {
                    tenant_id: t.clone(),
                    pool: CachePool::trusted(TREE),
                    key: key.into(),
                    location: format!("entries/{key}"),
                    paths: vec![],
                    size_bytes: 100,
                    saved_at: now - ChronoDuration::days(used_days_ago),
                    last_used_at: now - ChronoDuration::days(used_days_ago),
                })
                .await
                .unwrap();
        }
        assert_eq!(files.evict(&t, now).await, 2);
        let left: Vec<String> = index
            .cache_entries(&t)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.key)
            .collect();
        assert_eq!(left, vec!["mid", "new"]);
    }

    #[tokio::test]
    async fn an_artifact_is_kept_from_a_failed_step_listed_downloaded_and_expired() {
        let store = Arc::new(DirStore::new());
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = use_case(store, index);
        let t = tenant();
        let run = uuid::Uuid::new_v4();
        let artifacts = StepArtifacts {
            name: "playwright-report".into(),
            paths: vec!["/out/playwright-report".into()],
            expire_in: Some("7d".into()),
        };
        let plan = files
            .plan(&step(&t, run), None, Some(&artifacts))
            .await
            .unwrap();
        let left = leave(&plan, 1, "report");
        assert!(files.keep(&step(&t, run), plan, &left).await.artifacts_kept);

        let listed = files.list_artifacts(&t, run).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "playwright-report");
        assert!(listed[0].expires_at - listed[0].created_at == ChronoDuration::days(7));

        let out = tempfile::NamedTempFile::new().unwrap();
        files
            .download_artifact(&t, run, "playwright-report", out.path())
            .await
            .unwrap()
            .expect("found");
        let mut a = tar::Archive::new(std::fs::File::open(out.path()).unwrap());
        let names: Vec<String> = a
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["out/playwright-report/content"]);

        let other = TenantId::new("u-bob").unwrap();
        assert!(files
            .download_artifact(&other, run, "playwright-report", out.path())
            .await
            .unwrap()
            .is_none());

        let (_, expired) = files.sweep(Utc::now() + ChronoDuration::days(8)).await;
        assert_eq!(expired, 1);
        assert!(files.list_artifacts(&t, run).await.unwrap().is_empty());
        let _unused: HashMap<(), ()> = HashMap::new();
    }

    /// Run a step that leaves `content` as the artifact `report`: whether it
    /// was kept.
    async fn keep_report(files: &StepFilesUseCase, run: uuid::Uuid, content: &str) -> bool {
        let t = tenant();
        let report = StepArtifacts {
            name: "report".into(),
            paths: vec!["/out/report".into()],
            expire_in: None,
        };
        let plan = files
            .plan(&step(&t, run), None, Some(&report))
            .await
            .unwrap();
        let left = leave(&plan, 0, content);
        files.keep(&step(&t, run), plan, &left).await.artifacts_kept
    }

    /// What the run's artifact `report` holds.
    async fn report_of(files: &StepFilesUseCase, run: uuid::Uuid) -> String {
        let out = tempfile::NamedTempFile::new().unwrap();
        files
            .download_artifact(&tenant(), run, "report", out.path())
            .await
            .expect("its files are there")
            .expect("its row is there");
        content_of(out.path())
    }

    /// Files without a row are found by nothing: not by a reader, and not by
    /// the sweep.
    #[tokio::test]
    async fn an_artifact_whose_row_is_refused_leaves_no_files() {
        let store = Arc::new(DirStore::new());
        let pool = sqlx::PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").unwrap();
        pool.close().await;
        let files = StepFilesUseCase::new(
            store.clone(),
            Arc::new(PostgresStepFileIndex::new(pool)),
            Arc::new(AllTrusted),
            CacheLimits::default(),
        );
        assert!(!keep_report(&files, uuid::Uuid::new_v4(), "one").await);
        assert_eq!(store.files(), 0);
    }

    #[tokio::test]
    async fn a_second_try_that_fails_leaves_what_the_first_one_kept() {
        let store = Arc::new(DirStore::new());
        let files = use_case(store.clone(), Arc::new(InMemoryStepFileIndex::default()));
        let run = uuid::Uuid::new_v4();
        assert!(keep_report(&files, run, "one").await);

        store.fails.store(true, SeqCst);
        assert!(!keep_report(&files, run, "two").await);
        store.fails.store(false, SeqCst);
        assert_eq!(report_of(&files, run).await, "one");
    }

    #[tokio::test]
    async fn a_second_try_that_is_kept_takes_the_place_of_the_first() {
        let store = Arc::new(DirStore::new());
        let files = use_case(store.clone(), Arc::new(InMemoryStepFileIndex::default()));
        let run = uuid::Uuid::new_v4();
        assert!(keep_report(&files, run, "one").await);
        assert!(keep_report(&files, run, "two").await);
        assert_eq!(report_of(&files, run).await, "two");
        assert_eq!(store.files(), 1, "the first one's files are gone");
    }

    /// The same, with the rows in PostgreSQL.
    #[tokio::test]
    async fn a_stored_row_names_the_files_of_the_last_try_alone() {
        use crate::infrastructure::repositories::test_db::TestDb;

        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let store = Arc::new(DirStore::new());
        let files = StepFilesUseCase::new(
            store.clone(),
            Arc::new(PostgresStepFileIndex::new(db.pool.clone())),
            Arc::new(AllTrusted),
            CacheLimits::default(),
        );
        let run = uuid::Uuid::new_v4();
        for content in ["one", "two"] {
            assert!(keep_report(&files, run, content).await);
            assert_eq!(report_of(&files, run).await, content);
            assert_eq!(store.files(), 1);
        }
        assert_eq!(files.list_artifacts(&tenant(), run).await.unwrap().len(), 1);
        db.drop().await;
    }

    /// A node that starts again before a day is over does not put its sweep
    /// off.
    #[tokio::test(start_paused = true)]
    async fn the_sweep_runs_at_the_nodes_start_and_then_daily() {
        use crate::application::cluster::{ClusterDutyRunner, DutyLeasing};
        use std::time::Duration;

        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = Arc::new(use_case(Arc::new(DirStore::new()), index.clone()));
        let run = uuid::Uuid::new_v4();
        let expired = RunArtifact {
            tenant_id: tenant(),
            execution_id: run,
            state_name: "TEST".into(),
            step_name: "test".into(),
            name: "report".into(),
            location: format!("{run}/report"),
            paths: vec![],
            size_bytes: 1,
            created_at: Utc::now() - ChronoDuration::days(90),
            expires_at: Utc::now() - ChronoDuration::hours(1),
        };
        let mut duties = ClusterDutyRunner::new(DutyLeasing::Solo);
        files.sweep_daily(&mut duties);

        index.add_artifact(&expired).await.unwrap();
        let running = duties.spawn();
        for wait in [Duration::from_secs(1), Duration::from_secs(24 * 3600)] {
            tokio::time::sleep(wait).await;
            let left = index.artifacts(&tenant(), run).await.unwrap();
            assert!(left.is_empty(), "after {wait:?}");
            index.add_artifact(&expired).await.unwrap();
        }
        running.shutdown().await;
    }

    /// An entry keeps its row until its files are gone, so the next pass finds
    /// them.
    #[tokio::test]
    async fn an_evicted_entry_whose_files_stay_is_tried_again() {
        let store = Arc::new(DirStore::new());
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = use_case(store.clone(), index.clone());
        let t = tenant();
        let run = uuid::Uuid::new_v4();
        let (_, _, saved) = run_step(&files, &t, run, "npm-a", "one").await;
        assert!(saved);
        let later = Utc::now() + ChronoDuration::days(8);

        store.refuses_removal.store(true, SeqCst);
        assert_eq!(files.evict(&t, later).await, 0);
        assert_eq!(index.cache_entries(&t).await.unwrap().len(), 1);

        store.refuses_removal.store(false, SeqCst);
        assert_eq!(files.evict(&t, later).await, 1);
        assert!(index.cache_entries(&t).await.unwrap().is_empty());
        assert_eq!(store.files(), 0);
    }

    /// ITEM-748: a save whose process died leaves files that no row names. The
    /// sweep removes them once no save can still be writing them, and leaves
    /// the files of every entry.
    #[tokio::test]
    async fn the_sweep_removes_what_a_save_that_was_cut_off_left() {
        let store = Arc::new(DirStore::new());
        let files = use_case(store.clone(), Arc::new(InMemoryStepFileIndex::default()));
        let t = tenant();
        save(&files, &t, "npm-a", &["/root/.npm"]).await;
        let part = tempfile::NamedTempFile::new().unwrap();
        store
            .put(&t, CACHE_VOLUME, "entries/cut-off/0.tar", part.path(), None)
            .await
            .unwrap();

        files.sweep(Utc::now()).await;
        assert_eq!(store.files(), 2, "it may still be written");

        files.sweep(Utc::now() + ChronoDuration::days(2)).await;
        assert_eq!(store.files(), 1);
        let plan = files
            .plan(
                &step(&t, uuid::Uuid::new_v4()),
                Some(&cache_of("npm-a", &["/root/.npm"])),
                None,
            )
            .await
            .unwrap();
        assert_eq!(plan.restored_key.as_deref(), Some("npm-a"));
    }

    /// ITEM-748: the archives a container was given are fetched again for the
    /// next one, and an entry that is gone by then restores nothing.
    #[tokio::test]
    async fn a_plans_archives_can_be_fetched_again_while_the_entry_is_there() {
        let store = Arc::new(DirStore::new());
        let files = use_case(store.clone(), Arc::new(InMemoryStepFileIndex::default()));
        let t = tenant();
        save(&files, &t, "npm-a", &["/root/.npm"]).await;
        let plan = files
            .plan(
                &step(&t, uuid::Uuid::new_v4()),
                Some(&cache_of("npm-a", &["/root/.npm"])),
                None,
            )
            .await
            .unwrap();
        plan.remove_restored().await;
        assert!(!plan.restore[0].tar.exists());

        assert_eq!(files.restore_again(&plan).await, plan.restore);
        assert_eq!(content_of(&plan.restore[0].tar), "kept");

        store.fails.store(true, SeqCst);
        assert!(files.restore_again(&plan).await.is_empty());
        assert!(!plan.restore[0].tar.exists(), "nothing unused stays");
    }

    /// What the runs of a test are, by id; a run it does not name has no
    /// record.
    #[derive(Default)]
    struct Pools(parking_lot::Mutex<HashMap<uuid::Uuid, RunPools>>);

    impl Pools {
        /// A run of [`TREE`] that writes `pool`.
        fn run(&self, pool: CachePool) -> uuid::Uuid {
            self.run_of(RunPools::new(pool, Some(CachePool::trusted(TREE))))
        }

        fn run_of(&self, pools: RunPools) -> uuid::Uuid {
            let run = uuid::Uuid::new_v4();
            self.0.lock().insert(run, pools);
            run
        }
    }

    #[async_trait::async_trait]
    impl CachePools for Pools {
        async fn pool_of(&self, _: &TenantId, run: uuid::Uuid) -> anyhow::Result<RunPools> {
            self.0
                .lock()
                .get(&run)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("workflow execution {run} has no record"))
        }
    }

    /// Run a step that caches under `key` and leaves `content`: the key it
    /// restored, what that held, and whether it saved.
    async fn run_step(
        files: &StepFilesUseCase,
        tenant: &TenantId,
        run: uuid::Uuid,
        key: &str,
        content: &str,
    ) -> (Option<String>, Option<String>, bool) {
        let plan = files
            .plan(&step(tenant, run), Some(&npm(key)), None)
            .await
            .unwrap();
        let held = plan.restore.first().map(|r| content_of(&r.tar));
        let left = leave(&plan, 0, content);
        let outcome = files.keep(&step(tenant, run), plan, &left).await;
        (outcome.restored_key, held, outcome.cache_saved)
    }

    /// AEGIS ADR-050 E10: a run restores from its own pool, then from the
    /// trusted one, by its key or by a restore key.
    #[tokio::test]
    async fn a_run_restores_from_its_own_pool_then_from_the_common_one() {
        let pools = Arc::new(Pools::default());
        let files = StepFilesUseCase::new(
            Arc::new(DirStore::new()),
            Arc::new(InMemoryStepFileIndex::default()),
            pools.clone(),
            CacheLimits::default(),
        );
        let t = tenant();
        for own in ["proposed|t|lane:feat/x", "run|t|lane:feat/x"] {
            let own = CachePool::named(own);
            let key = format!("npm-{}", uuid::Uuid::new_v4());
            let (_, _, saved) =
                run_step(&files, &t, pools.run(own.clone()), &key, "the lane").await;
            assert!(saved, "a run keeps a cache of its own");

            let trusted = pools.run(CachePool::trusted(TREE));
            let (restored, held, saved) = run_step(&files, &t, trusted, &key, "trunk").await;
            assert_ne!(held.as_deref(), Some("the lane"), "restored {restored:?}");
            assert_ne!(restored.as_ref(), Some(&key));
            assert!(saved, "another pool's entry does not stand for the key");

            let again = pools.run(CachePool::trusted(TREE));
            let (_, held, _) = run_step(&files, &t, again, &key, "x").await;
            assert_eq!(held.as_deref(), Some("trunk"));

            // Each pool keeps its own entry, and falls back on the trusted one.
            let (_, held, _) = run_step(&files, &t, pools.run(own.clone()), &key, "x").await;
            assert_eq!(held.as_deref(), Some("the lane"));
            let lane = CachePool::named("run|t|lane:another");
            let (_, held, saved) = run_step(&files, &t, pools.run(lane), &key, "x").await;
            assert_eq!(held.as_deref(), Some("trunk"));
            assert!(!saved, "a key that can be restored is not saved again");
        }
    }

    /// AEGIS ADR-050 E13: a run restores from the common pool of its own
    /// tree alone. Neither a run of no tree, nor a lane's run, nor a trunk
    /// run restores what another tree's trunk run saved, by its key or by a
    /// restore key.
    #[tokio::test]
    async fn a_run_restores_nothing_of_another_trees_common_pool() {
        let pools = Arc::new(Pools::default());
        let files = StepFilesUseCase::new(
            Arc::new(DirStore::new()),
            Arc::new(InMemoryStepFileIndex::default()),
            pools.clone(),
            CacheLimits::default(),
        );
        let t = tenant();
        let theirs = CachePool::trusted("carbon-forge:instance:i:workspace:w:tree:u");
        let of_theirs = || RunPools::new(theirs.clone(), None);
        let run = pools.run_of(of_theirs());
        let (_, _, saved) = run_step(&files, &t, run, "npm-a", "theirs").await;
        assert!(saved);

        let ours = CachePool::trusted(TREE);
        let lane = |name: &str| CachePool::named(format!("run|t|lane:{name}"));
        for (own, trusted) in [
            (CachePool::named("other|tenant|none"), None),
            (lane("feat/x"), Some(ours.clone())),
            (ours.clone(), None),
        ] {
            let said = format!("{own:?}");
            let pools_of = || RunPools::new(own.clone(), trusted.clone());
            // By a restore key, while its own pools hold nothing.
            let first = pools.run_of(pools_of());
            let (restored, held, saved) = run_step(&files, &t, first, "npm-b", "ours").await;
            assert_eq!((restored, held), (None, None), "{said}");
            assert!(saved, "{said}");
            // By the very key the other tree saved.
            let second = pools.run_of(pools_of());
            let (restored, held, saved) = run_step(&files, &t, second, "npm-a", "ours").await;
            assert_ne!(
                held.as_deref(),
                Some("theirs"),
                "{said} restored {restored:?}"
            );
            assert_ne!(restored.as_deref(), Some("npm-a"), "{said}");
            assert!(
                saved,
                "another tree's entry does not stand for the key: {said}"
            );
        }

        // A lane's run restores what its own tree's trunk run saved, and the
        // other tree's run still finds its own.
        let run = pools.run_of(RunPools::new(lane("feat/y"), Some(ours)));
        let (_, held, _) = run_step(&files, &t, run, "npm-a", "x").await;
        assert_eq!(held.as_deref(), Some("ours"));
        let (_, held, _) = run_step(&files, &t, pools.run_of(of_theirs()), "npm-a", "x").await;
        assert_eq!(held.as_deref(), Some("theirs"));
    }

    /// E7 item 2: no pool, the trusted one included, crosses a tenant.
    #[tokio::test]
    async fn no_pool_crosses_a_tenant() {
        let pools = Arc::new(Pools::default());
        let (alice, bob) = (tenant(), TenantId::new("u-bob").unwrap());
        let common = CachePool::trusted(TREE);
        let lane = CachePool::named("run|t|lane:feat/x");
        // The pool alice's entry is in, and the pool of bob's run.
        for (saved_in, asked_from) in [(&common, &common), (&lane, &lane), (&common, &lane)] {
            // Nothing is kept from one case to the next: a run also restores
            // what its tenant has in the common pool.
            let files = StepFilesUseCase::new(
                Arc::new(DirStore::new()),
                Arc::new(InMemoryStepFileIndex::default()),
                pools.clone(),
                CacheLimits::default(),
            );
            let run = pools.run(saved_in.clone());
            let (_, _, saved) = run_step(&files, &alice, run, "npm-a", "alice's").await;
            assert!(saved, "{saved_in:?}");
            let run = pools.run(asked_from.clone());
            let (restored, held, _) = run_step(&files, &bob, run, "npm-a", "bob's").await;
            assert_eq!((restored, held), (None, None), "{asked_from:?}");
            let run = pools.run(saved_in.clone());
            let (_, held, _) = run_step(&files, &alice, run, "npm-a", "x").await;
            assert_eq!(held.as_deref(), Some("alice's"));
        }
    }

    /// A run that cannot be read is given no cache, and still runs and keeps
    /// its artifacts.
    #[tokio::test]
    async fn a_run_with_no_record_reads_and_writes_no_cache() {
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = StepFilesUseCase::new(
            Arc::new(DirStore::new()),
            index.clone(),
            Arc::new(Pools::default()),
            CacheLimits::default(),
        );
        let t = tenant();
        let run = uuid::Uuid::new_v4();
        let report = StepArtifacts {
            name: "report".into(),
            paths: vec!["/out/report".into()],
            expire_in: None,
        };
        let plan = files
            .plan(&step(&t, run), Some(&npm("npm-a")), Some(&report))
            .await
            .expect("a cache never fails a step");
        let left = leave(&plan, 0, "x");
        let outcome = files.keep(&step(&t, run), plan, &left).await;
        assert!(!outcome.cache_saved);
        assert!(outcome.artifacts_kept);
        assert!(index.cache_entries(&t).await.unwrap().is_empty());
    }

    /// Past the tenant's bytes, the trusted pool's entries go last, however
    /// recently the others were used.
    #[tokio::test]
    async fn eviction_by_size_takes_the_common_pool_last() {
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = StepFilesUseCase::new(
            Arc::new(DirStore::new()),
            index.clone(),
            Arc::new(Pools::default()),
            CacheLimits {
                max_bytes_per_tenant: 250,
                evict_after_days: 7,
            },
        );
        let t = tenant();
        let now = Utc::now();
        let lane = CachePool::named("run|t|lane:feat/x");
        for (pool, key, used_days_ago) in [
            (CachePool::trusted(TREE), "old", 3),
            (CachePool::trusted(TREE), "mid", 2),
            (lane.clone(), "new", 1),
            (lane, "newest", 0),
        ] {
            index
                .add_cache_entry(&CacheEntry {
                    tenant_id: t.clone(),
                    pool,
                    key: key.into(),
                    location: format!("entries/{key}"),
                    paths: vec![],
                    size_bytes: 100,
                    saved_at: now - ChronoDuration::days(used_days_ago),
                    last_used_at: now - ChronoDuration::days(used_days_ago),
                })
                .await
                .unwrap();
        }
        assert_eq!(files.evict(&t, now).await, 2);
        let left: Vec<String> = index
            .cache_entries(&t)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.key)
            .collect();
        assert_eq!(left, vec!["old", "mid"]);
    }

    /// AEGIS ADR-050 E13 item 5: every tree's common pool goes last.
    #[tokio::test]
    async fn eviction_by_size_takes_every_trees_common_pool_last() {
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = StepFilesUseCase::new(
            Arc::new(DirStore::new()),
            index.clone(),
            Arc::new(Pools::default()),
            CacheLimits {
                max_bytes_per_tenant: 250,
                evict_after_days: 7,
            },
        );
        let t = tenant();
        let now = Utc::now();
        let lane = CachePool::named("run|tree-a|lane:feat/x");
        for (pool, key, used_days_ago) in [
            (CachePool::named("trusted|tree-a"), "old", 3),
            (CachePool::named("trusted|tree-b"), "mid", 2),
            (lane.clone(), "new", 1),
            (lane, "newest", 0),
        ] {
            index
                .add_cache_entry(&CacheEntry {
                    tenant_id: t.clone(),
                    pool,
                    key: key.into(),
                    location: format!("entries/{key}"),
                    paths: vec![],
                    size_bytes: 100,
                    saved_at: now - ChronoDuration::days(used_days_ago),
                    last_used_at: now - ChronoDuration::days(used_days_ago),
                })
                .await
                .unwrap();
        }
        assert_eq!(files.evict(&t, now).await, 2);
        let left: Vec<String> = index
            .cache_entries(&t)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.key)
            .collect();
        assert_eq!(left, vec!["old", "mid"]);
    }

    /// A cache of `paths` under exactly `key`.
    fn cache_of(key: &str, paths: &[&str]) -> StepCache {
        StepCache {
            key: key.to_string(),
            restore_keys: Vec::new(),
            paths: paths.iter().map(|path| path.to_string()).collect(),
        }
    }

    /// Run a step that saves `paths` under `key`.
    async fn save(files: &StepFilesUseCase, tenant: &TenantId, key: &str, paths: &[&str]) {
        let run = uuid::Uuid::new_v4();
        let plan = files
            .plan(&step(tenant, run), Some(&cache_of(key, paths)), None)
            .await
            .unwrap();
        let left = leave(&plan, 0, "kept");
        assert!(
            files
                .keep(&step(tenant, run), plan, &left)
                .await
                .cache_saved
        );
    }

    /// AEGIS ADR-050 E7 item 3: of an entry's paths, those the restoring step
    /// names are put back, and no other.
    #[tokio::test]
    async fn an_entrys_path_that_the_step_does_not_name_is_not_restored() {
        let files = use_case(
            Arc::new(DirStore::new()),
            Arc::new(InMemoryStepFileIndex::default()),
        );
        let t = tenant();
        save(&files, &t, "npm-a", &["/root/.npm", "/etc/profile.d"]).await;

        let plan = files
            .plan(
                &step(&t, uuid::Uuid::new_v4()),
                Some(&cache_of("npm-a", &["/root/.npm/"])),
                None,
            )
            .await
            .unwrap();
        let parents: Vec<&str> = plan.restore.iter().map(|r| r.parent.as_str()).collect();
        assert_eq!(parents, vec!["/root"]);
        assert_eq!(plan.restored_key.as_deref(), Some("npm-a"));
        assert_eq!(plan.notes.len(), 1, "{:?}", plan.notes);
        assert_eq!(
            plan.notes[0],
            "[aegis] The cache entry 'npm-a' holds '/etc/profile.d', which this step's cache does not name, so that path was not restored."
        );
    }

    /// An entry that holds none of the step's paths restores nothing and is
    /// not counted as used. It stands for its key all the same (E7 item 4).
    #[tokio::test]
    async fn an_entry_of_other_paths_alone_restores_nothing() {
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = use_case(Arc::new(DirStore::new()), index.clone());
        let t = tenant();
        save(&files, &t, "npm-a", &["/etc/profile.d"]).await;

        let plan = files
            .plan(
                &step(&t, uuid::Uuid::new_v4()),
                Some(&cache_of("npm-a", &["/root/.npm"])),
                None,
            )
            .await
            .unwrap();
        assert!(plan.restore.is_empty(), "{:?}", plan.restore);
        assert_eq!(plan.restored_key, None);
        assert!(plan.collect.is_empty(), "an entry never changes once saved");
        let entry = index
            .cache_entry(&t, &CachePool::trusted(TREE), "npm-a")
            .await
            .unwrap()
            .expect("the entry stays");
        assert_eq!(entry.last_used_at, entry.saved_at);
        assert_eq!(plan.notes.len(), 1, "{:?}", plan.notes);
    }

    /// An archive whose entries are named exactly as `names` are. A name that
    /// ends in '/' is a directory.
    fn archive_of(dir: &Path, names: &[&str]) -> PathBuf {
        let tar = dir.join("made.tar");
        let mut builder = tar::Builder::new(std::fs::File::create(&tar).unwrap());
        for name in names {
            let directory = name.ends_with('/');
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(if directory {
                tar::EntryType::Directory
            } else {
                tar::EntryType::Regular
            });
            header.set_size(if directory { 0 } else { 1 });
            header.set_mode(0o644);
            // Written as it is: the builder's own ways refuse some names.
            let bytes = name.as_bytes();
            header.as_old_mut().name[..bytes.len()].copy_from_slice(bytes);
            header.set_cksum();
            let data: &[u8] = if directory { b"" } else { b"x" };
            builder.append(&header, data).unwrap();
        }
        builder.finish().unwrap();
        tar
    }

    /// Keep an entry under `key` whose one archive, kept for `path`, holds
    /// `names`.
    async fn hold(
        store: &DirStore,
        index: &InMemoryStepFileIndex,
        tenant: &TenantId,
        key: &str,
        path: &str,
        names: &[&str],
    ) {
        let made = tempfile::tempdir().unwrap();
        let tar = archive_of(made.path(), names);
        let location = format!("entries/{key}");
        store
            .put(
                tenant,
                CACHE_VOLUME,
                &format!("{location}/0.tar"),
                &tar,
                None,
            )
            .await
            .unwrap();
        let now = Utc::now();
        let added = index
            .add_cache_entry(&CacheEntry {
                tenant_id: tenant.clone(),
                pool: CachePool::trusted(TREE),
                key: key.to_string(),
                location,
                paths: vec![KeptPath {
                    path: path.to_string(),
                    file: "0.tar".to_string(),
                }],
                size_bytes: 1,
                saved_at: now,
                last_used_at: now,
            })
            .await
            .unwrap();
        assert!(added, "{key}");
    }

    /// An archive is put back at its path's parent, so every entry of it lies
    /// under the path's own name, or the archive is not put back at all.
    #[tokio::test]
    async fn an_archive_that_is_not_of_its_path_is_not_restored() {
        let store = Arc::new(DirStore::new());
        let index = Arc::new(InMemoryStepFileIndex::default());
        let files = use_case(store.clone(), index.clone());
        let t = tenant();
        let cases: [(&str, &[&str]); 5] = [
            ("another-name", &["profile.d/content"]),
            ("a-second-name", &[".npm/content", "profile.d/content"]),
            ("up-and-out", &[".npm/../profile.d/content"]),
            ("from-the-root", &["/root/.npm/content"]),
            ("nothing", &[]),
        ];
        for (key, names) in cases {
            hold(&store, &index, &t, key, "/root/.npm", names).await;
            let plan = files
                .plan(
                    &step(&t, uuid::Uuid::new_v4()),
                    Some(&cache_of(key, &["/root/.npm"])),
                    None,
                )
                .await
                .unwrap();
            assert!(plan.restore.is_empty(), "{key}");
            assert_eq!(plan.restored_key, None, "{key}");
            assert_eq!(plan.notes.len(), 1, "{key}: {:?}", plan.notes);
            assert!(
                plan.notes[0]
                    .contains("an archive for '/root/.npm' that is not of that path alone"),
                "{key}: {}",
                plan.notes[0]
            );
        }

        let own = [".npm/", ".npm/content", "./.npm/more"];
        hold(&store, &index, &t, "its-own", "/root/.npm", &own).await;
        let plan = files
            .plan(
                &step(&t, uuid::Uuid::new_v4()),
                Some(&cache_of("its-own", &["/root/.npm"])),
                None,
            )
            .await
            .unwrap();
        assert_eq!(plan.restore.len(), 1);
        assert_eq!(plan.restore[0].parent, "/root");
        assert_eq!(plan.restored_key.as_deref(), Some("its-own"));
        assert!(plan.notes.is_empty(), "{:?}", plan.notes);
    }

    #[test]
    fn a_paths_parent_is_where_its_archive_goes_back() {
        assert_eq!(parent_of("/root/.npm"), "/root");
        assert_eq!(parent_of("/cache/target/"), "/cache");
        assert_eq!(parent_of("/out"), "/");
        assert_eq!(base_of("/root/.npm"), ".npm");
        assert_eq!(base_of("/cache/target/"), "target");
        assert_eq!(base_of("/out"), "out");
        assert!(same_path("/cache/target/", "/cache/target"));
        assert!(!same_path("/cache/target", "/cache/targets"));
    }
}
