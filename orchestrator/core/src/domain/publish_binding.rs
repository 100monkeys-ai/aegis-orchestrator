// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A Carbon tree's publish binding (AEGIS ADR-174 D6, Update of 2026-12-22)
//!
//! A publish binding lets the image builds of one Carbon tree's pipeline
//! runs push to a registry. It is tenant data, kept beside the workload
//! identity registry (ADR-164 W1) and changed only by the approval-gated
//! `aegis.publish.binding.*` tools, each change written with one
//! `admin_audit_log` row carrying the record before and after. It names:
//!
//! - the tree it serves, by its Carbon Forge instance, workspace and tree
//!   ids: the prefix of the workload `sub` Carbon Forge signs for that
//!   tree's pipeline runs (Carbon Forge ADR-0217,
//!   `carbon-forge:instance:<id>:workspace:<id>:tree:<id>:pipeline:<name>`);
//! - the registry, `host[/namespace]` (`ghcr.io/100monkeys-ai`);
//! - what the tree may push there: its images, each by its whole name
//!   (`aegis-runtime`; Update of 2026-12-24), or the folder its images are
//!   under (`nuclear-notes/`), never both. The credential may write every
//!   image of the registry, so this is the only wall between them;
//! - the vault path, in the tenant's own `secrets/`, whose `username` and
//!   `password` fields are the push credential. The record holds the path,
//!   never a value.
//!
//! Its existence is the switch (Carbon Forge ADR-0229 D1.3, D1.6): a person
//! writes it at a tree's cutover, and until then no run of the tree pushes.
//! Which runs it is given to is the build host's to decide
//! ([`choose_publish_binding`] and the build host's binding source): a
//! workload run whose attested `sub` names the tree, never a proposed run,
//! never a run on a lane, and only for a destination it admits.
//!
//! The push of a run's images also carries its cut's archive commit as a
//! tag ([`source_tag`]): the one Carbon Forge signed into the run's token,
//! or, for a run that rendered its cut itself, the one that render recorded
//! ([`RunArchiveRenders`]).

use std::collections::BTreeSet;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::{RegistryChange, RegistryStatus};
use crate::domain::workspace_secrets::SecretRef;

/// The field of the binding's vault path that holds the registry user.
pub const USERNAME_FIELD: &str = "username";

/// The field of the binding's vault path that holds the registry password
/// or token.
pub const PASSWORD_FIELD: &str = "password";

/// What follows a tree's subject in a pipeline run's `sub`.
const PIPELINE_SEGMENT: &str = ":pipeline:";

/// The `admin_audit_log.action` of a put.
pub const PUBLISH_BINDING_PUT_ACTION: &str = "publish.binding_put";

/// The `admin_audit_log.action` of a delete.
pub const PUBLISH_BINDING_DELETED_ACTION: &str = "publish.binding_deleted";

/// A publish binding as a put gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishBindingSpec {
    /// The tenant's label for it, unique in the tenant.
    pub name: String,
    /// The Carbon Forge instance of the tree.
    pub instance_id: Uuid,
    /// The Carbon Forge workspace of the tree.
    pub workspace_id: Uuid,
    /// The Carbon Forge tree whose pipeline runs it serves.
    pub tree_id: Uuid,
    /// `host[/namespace]`, with no scheme and no credentials.
    pub registry: String,
    /// The destinations it admits, each a whole name. Empty when it names a
    /// folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    /// The folder of the destinations it admits, ending in `/`. Empty when it
    /// names its images.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub destination_prefix: String,
    /// A path in the tenant's `secrets/` whose `username` and `password`
    /// fields are the push credential.
    pub vault_path: String,
    #[serde(default)]
    pub status: RegistryStatus,
}

/// The workload subject of the tree `tree` of `workspace` on `instance`:
/// what Carbon Forge's `sub` for a pipeline run of that tree starts with.
pub fn tree_subject(instance: Uuid, workspace: Uuid, tree: Uuid) -> String {
    format!("carbon-forge:instance:{instance}:workspace:{workspace}:tree:{tree}")
}

impl PublishBindingSpec {
    /// The workload subject of the tree it serves.
    pub fn subject(&self) -> String {
        tree_subject(self.instance_id, self.workspace_id, self.tree_id)
    }

    /// Whether `sub` is a pipeline run of the tree it serves:
    /// `<subject>:pipeline:<name>`.
    pub fn serves(&self, sub: &str) -> bool {
        sub.strip_prefix(self.subject().as_str())
            .and_then(|rest| rest.strip_prefix(PIPELINE_SEGMENT))
            .is_some_and(|pipeline| !pipeline.is_empty())
    }

    /// Whether `destination`, a state's, is one of its images by its whole
    /// name, or names an image in its folder. A binding that names neither
    /// admits nothing.
    pub fn admits(&self, destination: &str) -> bool {
        let destination = destination.trim_matches('/');
        let in_folder = !self.destination_prefix.is_empty()
            && destination.len() > self.destination_prefix.len()
            && destination.starts_with(self.destination_prefix.as_str());
        in_folder || self.images.iter().any(|image| image == destination)
    }

    /// What it admits, as a sentence lists it.
    fn admitted(&self) -> impl Iterator<Item = &str> {
        self.images
            .iter()
            .map(String::as_str)
            .chain(Some(self.destination_prefix.as_str()).filter(|p| !p.is_empty()))
    }

    /// The first place both bindings admit, by its full name in the
    /// registry. A folder ends in `/` and holds what starts with it.
    fn shares(&self, other: &Self) -> Option<String> {
        let places = |spec: &Self| -> Vec<String> {
            spec.admitted()
                .map(|place| format!("{}/{place}", spec.registry))
                .collect()
        };
        let holds = |a: &str, b: &str| a == b || (a.ends_with('/') && b.starts_with(a));
        let theirs = places(other);
        places(self)
            .into_iter()
            .find(|mine| theirs.iter().any(|t| holds(mine, t) || holds(t, mine)))
    }
}

/// Refuse `spec` when it would let its tree push an image that an active
/// binding of another tree admits: one image has one tree.
pub fn refuse_a_shared_image(
    spec: &PublishBindingSpec,
    bindings: &[PublishBindingRecord],
) -> Result<(), String> {
    if spec.status != RegistryStatus::Active {
        return Ok(());
    }
    let taken = bindings
        .iter()
        .map(|b| &b.spec)
        .filter(|b| b.status == RegistryStatus::Active && b.subject() != spec.subject())
        .find_map(|b| spec.shares(b).map(|place| (place, &b.name)));
    match taken {
        None => Ok(()),
        Some((place, name)) => Err(format!(
            "{place:?} is admitted by the publish binding {name:?}, which serves another tree; one image has one tree, so nothing was changed"
        )),
    }
}

/// A stored binding. Its `revision` starts at 1 and moves on every put.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublishBindingRecord {
    pub id: Uuid,
    pub tenant_id: TenantId,
    #[serde(flatten)]
    pub spec: PublishBindingSpec,
    pub revision: i64,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn valid_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "`name` {name:?} must be 1 to 64 letters, digits, '-', '_' or '.'"
        ))
    }
}

/// A registry as a binding names it: `host[/namespace]`, lower case, with no
/// scheme, no credentials and no trailing `/`. The host carries a `.` or a
/// port, or is `localhost`, as an image reference's registry does.
pub fn validate_registry(registry: &str) -> Result<(), String> {
    let refused = |why: &str| {
        Err(format!(
            "`registry` {registry:?} {why}; give it as host[/namespace], e.g. ghcr.io/100monkeys-ai"
        ))
    };
    if registry.is_empty() || registry.len() > 255 {
        return refused("must be 1 to 255 characters");
    }
    if registry.contains("://") {
        return refused("carries a scheme");
    }
    if registry.contains('@') {
        return refused("carries credentials");
    }
    if registry != registry.to_ascii_lowercase() {
        return refused("must be lower case");
    }
    let segment_ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
    };
    if !registry.split('/').all(segment_ok) {
        return refused("has an empty segment or a character outside [a-z0-9._:-]");
    }
    let host = registry.split('/').next().unwrap_or_default();
    if !(host.contains('.') || host.contains(':') || host == "localhost") {
        return refused("names no registry host");
    }
    Ok(())
}

/// A destination prefix: relative, ending in `/`, of lower-case segments of
/// `[a-z0-9._-]` with no `.` or `..` segment.
pub fn validate_destination_prefix(prefix: &str) -> Result<(), String> {
    let refused = |why: &str| {
        Err(format!(
            "`destination_prefix` {prefix:?} {why}; give the path the tree's images are pushed under, ending in '/', e.g. nuclear-notes/"
        ))
    };
    if prefix.len() > 255 {
        return refused("is longer than 255 characters");
    }
    let Some(path) = prefix.strip_suffix('/') else {
        return refused("does not end in '/'");
    };
    if !path.split('/').all(segment_ok) {
        return refused("has an empty, '.' or '..' segment, or a character outside [a-z0-9._-]");
    }
    Ok(())
}

/// Whether `segment` may stand in an image's path.
fn segment_ok(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'))
}

/// The most images one binding names.
const IMAGES_MAX: usize = 64;

/// The images a binding names: each a whole name, relative to the registry,
/// of lower-case segments, with no tag, no digest and no pattern, and once.
pub fn validate_images(images: &[String]) -> Result<(), String> {
    if images.len() > IMAGES_MAX {
        return Err(format!(
            "`images` names {} images, and at most {IMAGES_MAX}",
            images.len()
        ));
    }
    let mut seen = BTreeSet::new();
    for image in images {
        if image.len() > 255 || !image.split('/').all(segment_ok) {
            return Err(format!(
                "`images` {image:?} is no image's name; give the whole name without the registry and without a tag, e.g. aegis-runtime"
            ));
        }
        if !seen.insert(image) {
            return Err(format!("`images` names {image:?} twice"));
        }
    }
    Ok(())
}

/// Registries whose first folder is an owner: that folder alone is every
/// image the owner has.
const OWNER_REGISTRIES: [&str; 3] = ["ghcr.io", "docker.io", "quay.io"];

/// What a binding admits: named images or one folder, one of the two, and
/// never everything an owner has.
fn validate_admitted(spec: &PublishBindingSpec) -> Result<(), String> {
    if !spec.images.is_empty() {
        if !spec.destination_prefix.is_empty() {
            return Err(
                "a publish binding names its `images` or a `destination_prefix`, not both".into(),
            );
        }
        return validate_images(&spec.images);
    }
    if spec.destination_prefix.is_empty() {
        return Err(
            "a publish binding with no `images` and no `destination_prefix` allows nothing; name each image the tree may push".into(),
        );
    }
    validate_destination_prefix(&spec.destination_prefix)?;
    let one_folder = spec.destination_prefix.matches('/').count() == 1;
    if one_folder && OWNER_REGISTRIES.contains(&spec.registry.as_str()) {
        return Err(format!(
            "`destination_prefix` {:?} on {} is every image of that owner; name the tree's `images`, or a folder of the owner's",
            spec.destination_prefix, spec.registry
        ));
    }
    Ok(())
}

/// A vault path: relative to the tenant's own `secrets/`, segments of
/// `[A-Za-z0-9._-]` with no `.` or `..` segment, and no field: the binding
/// reads its `username` and `password`.
pub fn validate_vault_path(path: &str) -> Result<(), String> {
    let refused = |why: &str| {
        Err(format!(
            "`vault_path` {path:?} {why}; give a path inside the workspace's secrets whose username and password fields are the push credential"
        ))
    };
    if path.contains('#') {
        return refused("names a field");
    }
    if path.starts_with('/') {
        return refused("is absolute");
    }
    if SecretRef::parse(&format!("{path}#{USERNAME_FIELD}")).is_none() {
        return refused("leaves the store or has a segment outside [A-Za-z0-9._-]");
    }
    Ok(())
}

/// The rules a publish binding meets when it is put.
pub fn validate_publish_binding(spec: &PublishBindingSpec) -> Result<(), String> {
    valid_name(&spec.name)?;
    for (field, id) in [
        ("instance_id", spec.instance_id),
        ("workspace_id", spec.workspace_id),
        ("tree_id", spec.tree_id),
    ] {
        if id.is_nil() {
            return Err(format!(
                "`{field}` must name the Carbon Forge tree's {}, not the nil id",
                field.trim_end_matches("_id")
            ));
        }
    }
    validate_registry(&spec.registry)?;
    validate_admitted(spec)?;
    validate_vault_path(&spec.vault_path)
}

/// The binding a run of workload subject `sub` pushes `destination` under,
/// from the tenant's `bindings`: `None` when no active binding serves `sub`;
/// a refusal, in its own sentence, when one does and no active one serving
/// it admits `destination`, or when two do.
pub fn choose_publish_binding<'a>(
    bindings: &'a [PublishBindingRecord],
    sub: &str,
    destination: &str,
) -> Result<Option<&'a PublishBindingRecord>, String> {
    let serving: Vec<&PublishBindingRecord> = bindings
        .iter()
        .filter(|b| b.spec.status == RegistryStatus::Active && b.spec.serves(sub))
        .collect();
    if serving.is_empty() {
        return Ok(None);
    }
    let admitting: Vec<&PublishBindingRecord> = serving
        .iter()
        .copied()
        .filter(|b| b.spec.admits(destination))
        .collect();
    match admitting.as_slice() {
        [one] => Ok(Some(*one)),
        [] => {
            let admitted: BTreeSet<&str> = serving.iter().flat_map(|b| b.spec.admitted()).collect();
            Err(format!(
                "destination {destination:?} is none of the images or folders this tree's publish binding allows ({}), so nothing was built",
                admitted.into_iter().collect::<Vec<_>>().join(", ")
            ))
        }
        many => {
            let names: Vec<&str> = many.iter().map(|b| b.spec.name.as_str()).collect();
            Err(format!(
                "destination {destination:?} is admitted by more than one publish binding of this tree ({}), so nothing was built; delete all but one",
                names.join(", ")
            ))
        }
    }
}

/// `commit` as an image tag, when it is a full git commit id: 40 or 64
/// lower-case hex digits.
pub fn source_tag(commit: &str) -> Option<String> {
    let full = matches!(commit.len(), 40 | 64)
        && commit
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'a'..='f'));
    full.then(|| commit.to_string())
}

/// `admin_audit_log.target_resource` of a binding's rows.
pub fn publish_binding_target(id: Uuid) -> String {
    format!("publish-binding:{id}")
}

/// One `admin_audit_log` row as a change writes it.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishAuditRow {
    pub actor_id: String,
    pub action: &'static str,
    pub target_resource: String,
    pub before_state: Option<Value>,
    pub after_state: Option<Value>,
}

impl PublishAuditRow {
    /// The row of `change`, made by `actor`, as `action`.
    pub fn of(
        actor: &str,
        action: &'static str,
        change: &RegistryChange<PublishBindingRecord>,
    ) -> Self {
        let id = change
            .after
            .as_ref()
            .or(change.before.as_ref())
            .map(|b| b.id)
            .unwrap_or_default();
        Self {
            actor_id: actor.to_string(),
            action,
            target_resource: publish_binding_target(id),
            before_state: change
                .before
                .as_ref()
                .and_then(|r| serde_json::to_value(r).ok()),
            after_state: change
                .after
                .as_ref()
                .and_then(|r| serde_json::to_value(r).ok()),
        }
    }
}

/// Where publish bindings are kept. Every write changes its record and
/// appends its [`PublishAuditRow`] in one transaction.
#[async_trait]
pub trait PublishBindingRepository: Send + Sync {
    /// The tenant's bindings, by name.
    async fn list(&self, tenant: &TenantId) -> Result<Vec<PublishBindingRecord>, RepositoryError>;

    /// The tenant's binding `name`.
    async fn find(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<PublishBindingRecord>, RepositoryError>;

    /// Create the binding `spec.name` at revision 1, or replace it and move
    /// its revision on by one, as `actor`.
    async fn put(
        &self,
        tenant: &TenantId,
        spec: &PublishBindingSpec,
        actor: &str,
    ) -> Result<RegistryChange<PublishBindingRecord>, RepositoryError>;

    /// Delete the binding `name`, as `actor`; `None` when there was none.
    async fn delete(
        &self,
        tenant: &TenantId,
        name: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<PublishBindingRecord>>, RepositoryError>;
}

/// The bindings in process: for tests and for a node with no database.
#[derive(Default)]
pub struct InMemoryPublishBindingRepository {
    state: parking_lot::Mutex<InMemoryState>,
}

#[derive(Default)]
struct InMemoryState {
    bindings: Vec<PublishBindingRecord>,
    audit: Vec<PublishAuditRow>,
}

impl InMemoryPublishBindingRepository {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every audit row written, oldest first.
    pub fn audit_rows(&self) -> Vec<PublishAuditRow> {
        self.state.lock().audit.clone()
    }
}

#[async_trait]
impl PublishBindingRepository for InMemoryPublishBindingRepository {
    async fn list(&self, tenant: &TenantId) -> Result<Vec<PublishBindingRecord>, RepositoryError> {
        let mut out: Vec<_> = self
            .state
            .lock()
            .bindings
            .iter()
            .filter(|b| &b.tenant_id == tenant)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        Ok(out)
    }

    async fn find(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<PublishBindingRecord>, RepositoryError> {
        Ok(self
            .state
            .lock()
            .bindings
            .iter()
            .find(|b| &b.tenant_id == tenant && b.spec.name == name)
            .cloned())
    }

    async fn put(
        &self,
        tenant: &TenantId,
        spec: &PublishBindingSpec,
        actor: &str,
    ) -> Result<RegistryChange<PublishBindingRecord>, RepositoryError> {
        let mut state = self.state.lock();
        let now = Utc::now();
        let at = state
            .bindings
            .iter()
            .position(|b| &b.tenant_id == tenant && b.spec.name == spec.name);
        let before = at.map(|i| state.bindings[i].clone());
        let after = match &before {
            Some(old) => PublishBindingRecord {
                spec: spec.clone(),
                revision: old.revision + 1,
                updated_at: now,
                ..old.clone()
            },
            None => PublishBindingRecord {
                id: Uuid::new_v4(),
                tenant_id: tenant.clone(),
                spec: spec.clone(),
                revision: 1,
                created_by: actor.to_string(),
                created_at: now,
                updated_at: now,
            },
        };
        match at {
            Some(i) => state.bindings[i] = after.clone(),
            None => state.bindings.push(after.clone()),
        }
        let change = RegistryChange {
            before,
            after: Some(after),
        };
        state.audit.push(PublishAuditRow::of(
            actor,
            PUBLISH_BINDING_PUT_ACTION,
            &change,
        ));
        Ok(change)
    }

    async fn delete(
        &self,
        tenant: &TenantId,
        name: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<PublishBindingRecord>>, RepositoryError> {
        let mut state = self.state.lock();
        let Some(at) = state
            .bindings
            .iter()
            .position(|b| &b.tenant_id == tenant && b.spec.name == name)
        else {
            return Ok(None);
        };
        let before = state.bindings.remove(at);
        let change = RegistryChange {
            before: Some(before),
            after: None,
        };
        state.audit.push(PublishAuditRow::of(
            actor,
            PUBLISH_BINDING_DELETED_ACTION,
            &change,
        ));
        Ok(Some(change))
    }
}

/// The archive commits a run's renders answered (AEGIS ADR-149 C2): what
/// the run's `archive_render` step recorded as Carbon Forge answered it, so
/// a build host pushing the run's images can tag them with it.
#[async_trait]
pub trait RunArchiveRenders: Send + Sync {
    /// Record that the run `run` rendered the cut `cut` of `tree` as the
    /// archive commit `commit`. A second record of the same render keeps
    /// the last commit.
    async fn record(
        &self,
        tenant: &TenantId,
        run: Uuid,
        tree: &str,
        cut: &str,
        commit: &str,
    ) -> Result<(), RepositoryError>;

    /// The distinct commits the run's renders answered, sorted.
    async fn commits(&self, tenant: &TenantId, run: Uuid) -> Result<Vec<String>, RepositoryError>;
}

/// One render held in process: its tenant, run, tree, cut and commit.
type HeldRender = (TenantId, Uuid, String, String, String);

/// A run's renders in process: for tests and for a node with no database.
#[derive(Default)]
pub struct InMemoryRunArchiveRenders {
    renders: parking_lot::Mutex<Vec<HeldRender>>,
}

impl InMemoryRunArchiveRenders {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl RunArchiveRenders for InMemoryRunArchiveRenders {
    async fn record(
        &self,
        tenant: &TenantId,
        run: Uuid,
        tree: &str,
        cut: &str,
        commit: &str,
    ) -> Result<(), RepositoryError> {
        let mut renders = self.renders.lock();
        renders.retain(|(t, r, tr, c, _)| !(t == tenant && *r == run && tr == tree && c == cut));
        renders.push((
            tenant.clone(),
            run,
            tree.to_string(),
            cut.to_string(),
            commit.to_string(),
        ));
        Ok(())
    }

    async fn commits(&self, tenant: &TenantId, run: Uuid) -> Result<Vec<String>, RepositoryError> {
        let commits: BTreeSet<String> = self
            .renders
            .lock()
            .iter()
            .filter(|(t, r, ..)| t == tenant && *r == run)
            .map(|(.., commit)| commit.clone())
            .collect();
        Ok(commits.into_iter().collect())
    }
}

#[cfg(test)]
#[path = "publish_binding_tests.rs"]
mod tests;
