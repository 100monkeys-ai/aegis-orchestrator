// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Tool dispatch handlers for storage, volume, git, and script operations.

use serde_json::{json, Value};

use crate::application::file_operations_service::FileOperationsError;
use crate::application::git_clone_executor::PUSH_FROM_A_VOLUME_GOES_TO_ORIGIN;
use crate::application::git_repo_service::{
    repository_deletion_answer, GitRepoError, RepositoryActionAnswer, RepositoryActionError,
    RunRepositoryError, LAND_IS_THE_WORKFLOWS, RUN_HOLDS_NO_REPOSITORY,
};
use crate::application::script_service::ScriptServiceError;
use crate::application::tool_invocation_service::ToolInvocationResult;
use crate::application::user_volume_service::{QuotaReading, UserVolumeError, VolumeWithUsage};
use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use crate::domain::seal_session::{CallerAnswer, InternalFailure, SealSessionError};
use crate::domain::tool_approval::SUMMARY_ARGUMENT_CHARS;

use super::ToolInvocationService;

// ============================================================================
// Identity helpers
// ============================================================================

fn user_sub(identity: Option<&UserIdentity>) -> String {
    identity
        .map(|i| i.sub.clone())
        .unwrap_or_else(|| "anonymous".to_string())
}

fn user_tier(identity: Option<&UserIdentity>) -> ZaruTier {
    match identity.map(|i| &i.identity_kind) {
        Some(IdentityKind::ConsumerUser { zaru_tier, .. }) => zaru_tier.clone(),
        _ => ZaruTier::Enterprise,
    }
}

/// The person a volume or file tool acts for: their `sub`, and the plan whose
/// limits hold. Volumes belong to a person (AEGIS ADR-079), so a call for
/// nobody, and one of an operator, a service account or a workload, which have
/// no plan, is 403 `CREDENTIAL_BINDING_REQUIRED`. A member of an enterprise
/// tenant's realm has the Enterprise plan.
fn storage_caller(
    identity: Option<&UserIdentity>,
    tool: &str,
) -> Result<(String, ZaruTier), SealSessionError> {
    let refused = |why: &str| {
        let message = format!("{tool}: volumes and files belong to a person, and {why}");
        SealSessionError::InvalidArguments(message.clone())
            .answered(CallerAnswer::CredentialBindingRequired { message })
    };
    let identity = identity.ok_or_else(|| refused("this run acts for no person"))?;
    let tier = match &identity.identity_kind {
        IdentityKind::ConsumerUser { zaru_tier, .. } => zaru_tier.clone(),
        IdentityKind::TenantUser { .. } => ZaruTier::Enterprise,
        IdentityKind::Operator { .. }
        | IdentityKind::ServiceAccount { .. }
        | IdentityKind::Workload { .. } => {
            return Err(refused("this call's identity has no plan for them"));
        }
    };
    Ok((identity.sub.clone(), tier))
}

fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, SealSessionError> {
    args.get(key).and_then(|v| v.as_str()).ok_or_else(|| {
        SealSessionError::InvalidArguments(format!(
            "required field '{key}' is missing or not a string"
        ))
    })
}

fn require_i64(args: &Value, key: &str) -> Result<i64, SealSessionError> {
    args.get(key).and_then(|v| v.as_i64()).ok_or_else(|| {
        SealSessionError::InvalidArguments(format!(
            "required field '{key}' is missing or not an integer"
        ))
    })
}

fn commit_author(identity: Option<&UserIdentity>) -> (String, String) {
    let name = identity
        .and_then(|i| i.name.clone())
        .unwrap_or_else(|| "User".to_string());
    let email = identity
        .and_then(|i| i.email.clone())
        .unwrap_or_else(|| "user@aegis.local".to_string());
    (name, email)
}

type ToolResult = Result<ToolInvocationResult, SealSessionError>;

/// The refusal of a run whose record could not be read (aegis-architecture
/// ITEM-316): never read as "no run".
const RUN_RECORD_UNREADABLE: &str = "the run's record could not be read";

/// The commits of a push or a landing as its card shows them: how many,
/// counted since the run began or against the tree's record of its origin,
/// then the newest, one a line, as many as the gate shows of one argument
/// ([`SUMMARY_ARGUMENT_CHARS`]), and last how many are not named.
fn commits_shown(
    commits: &crate::application::git_clone_executor::CommitsToPush,
    since_the_run: bool,
) -> String {
    let counted_from = if since_the_run {
        "since the run began"
    } else {
        "not on origin"
    };
    let mut shown = format!("{} {counted_from}", commits.count);
    // No last line is longer than one that names none.
    let last = format!("\nand {} older", commits.count);
    let mut room = SUMMARY_ARGUMENT_CHARS.saturating_sub(shown.len() + last.len());
    let mut named = 0;
    for commit in &commits.newest {
        let line = commit.chars().count() + 1;
        if line > room {
            break;
        }
        room -= line;
        named += 1;
        shown.push('\n');
        shown.push_str(commit);
    }
    let more = commits.count.saturating_sub(named);
    if more > 0 {
        shown.push_str(&format!("\nand {more} older"));
    }
    shown
}

/// The push of a repository's branch, whose card shows the commits it sends
/// (AEGIS ADR-151).
pub(super) const PUSH_TOOL: &str = "aegis.git.push";

/// A git call made inside a run (AEGIS ADR-136 G7a).
struct RunGitCall {
    run: uuid::Uuid,
    agent_id: crate::domain::agent::AgentId,
    entries: Vec<crate::domain::git_repo::RunRepository>,
}

fn ok_direct(value: Value) -> ToolResult {
    Ok(ToolInvocationResult::Direct(value))
}

// ============================================================================
// Refusals (AEGIS ADR-035, Update of 2026-10-04, R5, R6)
// ============================================================================
//
// A storage service's typed error is answered by its variant, where it is
// mapped: the caller is told their own business (not found, quota, conflict,
// invalid input), named as they named it; anything else is an internal
// failure. The operator's log sees the error's text (`shown`); so does the
// inner loop, but for an internal failure (DEC-35).

fn shown(e: &impl std::fmt::Display) -> SealSessionError {
    SealSessionError::InternalError(e.to_string())
}

fn internal(e: &impl std::fmt::Display) -> SealSessionError {
    shown(e).answered(CallerAnswer::Internal(InternalFailure::Server))
}

/// A file operation's error, answered by the caller's own `volume_id` and
/// `path`. A not-found's own text names the storage backend's path, so it is
/// neither the answer nor what an agent is shown.
fn file_refusal(e: FileOperationsError, volume_id: &str, path: &str) -> SealSessionError {
    let answer = match &e {
        // A volume of another tenant or owner is answered as a missing one,
        // to the caller and to the agent (AEGIS ADR-035, R5 NOT_FOUND and
        // Update T1): one sentence, so existence is not told. Only the log
        // tells the two apart, for the operator.
        FileOperationsError::NotFound(_) | FileOperationsError::Unauthorized => {
            tracing::info!(volume_id, path, error = %e, "aegis.file: answered as not found");
            // Shown as invalid arguments: the inner loop reads a
            // `SealSessionError::NotFound` as a tool that is not available.
            let sentence = format!("Not found: '{path}' in volume '{volume_id}'.");
            return SealSessionError::InvalidArguments(sentence.clone())
                .answered(CallerAnswer::NotFound(sentence));
        }
        FileOperationsError::FileTooLarge => {
            CallerAnswer::QuotaExceeded("The file is larger than your tier allows.".to_string())
        }
        // The write would take the volume past its quota: the caller's own
        // limit, with the byte counts (aegis-architecture ITEM-87).
        FileOperationsError::QuotaExceeded { .. } => CallerAnswer::QuotaExceeded(e.to_string()),
        // The sentence names the caller's own path, the limit and what to do.
        FileOperationsError::FolderTooLong { .. } => CallerAnswer::InvalidArguments(e.to_string()),
        // The volume's usage could not be read, so the write was refused
        // (AEGIS ADR-079 clause 8): the storage the tool depends on did not
        // answer, and the sentence goes to the log.
        FileOperationsError::UsageUnreadable(_) => {
            CallerAnswer::Internal(InternalFailure::Upstream)
        }
        FileOperationsError::InvalidPath(_)
        | FileOperationsError::NotADirectory(_)
        | FileOperationsError::IsDirectory(_) => CallerAnswer::InvalidArguments(format!(
            "Invalid tool arguments: '{path}' is not a valid path in a volume."
        )),
        FileOperationsError::Fsal(_) | FileOperationsError::Repository(_) => {
            CallerAnswer::Internal(InternalFailure::Server)
        }
    };
    shown(&e).answered(answer)
}

/// A storage service's typed error, answered by its variant.
trait IntoRefusal {
    fn into_refusal(self) -> SealSessionError;
}

impl IntoRefusal for UserVolumeError {
    fn into_refusal(self) -> SealSessionError {
        let answer = match &self {
            UserVolumeError::NotFound(_) => CallerAnswer::NotFound(format!("Not found: {self}.")),
            UserVolumeError::Unauthorized => {
                CallerAnswer::NotFound("Not found: the volume you named.".to_string())
            }
            UserVolumeError::VolumeCountQuotaExceeded | UserVolumeError::StorageQuotaExceeded => {
                CallerAnswer::QuotaExceeded(format!("Quota exceeded: {self}."))
            }
            UserVolumeError::DuplicateName(_)
            | UserVolumeError::VolumeAttached
            | UserVolumeError::VolumeHeld(_)
            | UserVolumeError::RepositoryBusy(_) => {
                CallerAnswer::Conflict(format!("Conflict: {self}."))
            }
            UserVolumeError::UnknownTier
            | UserVolumeError::Repository(_)
            | UserVolumeError::VolumeService(_) => return internal(&self),
        };
        shown(&self).answered(answer)
    }
}

impl IntoRefusal for GitRepoError {
    fn into_refusal(self) -> SealSessionError {
        let answer = match &self {
            GitRepoError::TierLimitExceeded { .. } => {
                CallerAnswer::QuotaExceeded(format!("Quota exceeded: {self}."))
            }
            GitRepoError::TierFeatureNotIncluded { .. } => {
                CallerAnswer::QuotaExceeded(format!("Quota exceeded: {self}."))
            }
            GitRepoError::BindingNotFound | GitRepoError::NotOwned => CallerAnswer::NotFound(
                "Not found: the git repository binding you named.".to_string(),
            ),
            GitRepoError::UrlValidationFailed(_) | GitRepoError::SshHostKeys(_) => {
                CallerAnswer::InvalidArguments(format!("Invalid tool arguments: {self}"))
            }
            GitRepoError::CredentialNotYours
            | GitRepoError::GitHubCredentialElsewhere
            | GitRepoError::CredentialInAnotherWorkspace
            | GitRepoError::LabelNotMountable(_) => {
                CallerAnswer::InvalidArguments(self.to_string())
            }
            GitRepoError::NotUsableNow => CallerAnswer::Conflict(self.to_string()),
            // AEGIS ADR-136 G4a: a binding a run holds, in the run's words.
            GitRepoError::HeldByRun { .. } => CallerAnswer::Conflict(self.to_string()),
            GitRepoError::DoneThenRemoved(_) => CallerAnswer::Conflict(self.to_string()),
            GitRepoError::VolumeAttached | GitRepoError::VolumeHeld(_) => {
                CallerAnswer::Conflict(self.to_string())
            }
            // AEGIS ADR-136 G7c, G8a: a clean tree and a push the remote
            // refused as not a fast-forward, each in its own sentence alone.
            GitRepoError::NothingToCommit | GitRepoError::RemoteAhead { .. } => {
                CallerAnswer::Conflict(self.to_string())
            }
            // AEGIS ADR-151: a push of commits its person was not shown.
            GitRepoError::ChangedSinceShown => CallerAnswer::Conflict(self.to_string()),
            // AEGIS ADR-141 F8: a landing's ref moved on the remote, or is
            // a tag or a commit, each in its own sentence alone.
            GitRepoError::RefAhead { .. } | GitRepoError::NotABranch { .. } => {
                CallerAnswer::Conflict(self.to_string())
            }
            GitRepoError::BindingBusy(_) | GitRepoError::NoHeadBranch => {
                CallerAnswer::Conflict(format!("Conflict: {self}."))
            }
            GitRepoError::NotYetImplemented(_) => CallerAnswer::NotImplemented(self.to_string()),
            // The git library's text can carry the clone's local path: no
            // caller-facing message is built from the caller's own inputs at
            // this site, so it is answered as an upstream failure.
            GitRepoError::CloneFailed(_) | GitRepoError::GitFailed(_) => {
                CallerAnswer::Internal(InternalFailure::Upstream)
            }
            GitRepoError::Repository(_)
            | GitRepoError::SecretResolutionFailed(_)
            | GitRepoError::NotForGit(_)
            | GitRepoError::Internal(_)
            | GitRepoError::VolumeProvisioningFailed(_)
            | GitRepoError::WebhookRejected(_) => return internal(&self),
        };
        shown(&self).answered(answer)
    }
}

impl IntoRefusal for ScriptServiceError {
    fn into_refusal(self) -> SealSessionError {
        let answer = match &self {
            ScriptServiceError::NotFound => {
                CallerAnswer::NotFound("Not found: the script you named.".to_string())
            }
            ScriptServiceError::DuplicateName => {
                CallerAnswer::Conflict(format!("Conflict: {self}."))
            }
            ScriptServiceError::TierLimitExceeded { .. } => {
                CallerAnswer::QuotaExceeded(format!("Quota exceeded: {self}."))
            }
            ScriptServiceError::Domain(_) => {
                CallerAnswer::InvalidArguments(format!("Invalid tool arguments: {self}"))
            }
            ScriptServiceError::Repository(_) => return internal(&self),
        };
        shown(&self).answered(answer)
    }
}

fn not_configured(tool: &str, service: &str) -> ToolResult {
    Err(
        SealSessionError::InternalError(format!("{tool}: {service} not configured"))
            .answered(CallerAnswer::Internal(InternalFailure::Unavailable)),
    )
}

// ============================================================================
// File operations (aegis.file.*)
// ============================================================================

impl ToolInvocationService {
    pub(super) async fn invoke_aegis_file_list(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let (owner, _) = storage_caller(caller, "aegis.file.list")?;
        let svc = match &self.file_operations_service {
            Some(s) => s,
            None => return not_configured("aegis.file.list", "file operations service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        let volume_id = require_str(args, "volume_id")?;
        let path = require_str(args, "path")?;
        let vid = parse_volume_id(volume_id)?;

        let entries = svc
            .list_directory(&vid, &tenant_id, &owner, path)
            .await
            .map_err(|e| file_refusal(e, volume_id, path))?;

        ok_direct(serde_json::to_value(entries).unwrap_or(json!([])))
    }

    pub(super) async fn invoke_aegis_file_read(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let (owner, _) = storage_caller(caller, "aegis.file.read")?;
        let svc = match &self.file_operations_service {
            Some(s) => s,
            None => return not_configured("aegis.file.read", "file operations service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        let volume_id = require_str(args, "volume_id")?;
        let path = require_str(args, "path")?;
        let vid = parse_volume_id(volume_id)?;

        let content = svc
            .read_file(&vid, &tenant_id, &owner, path)
            .await
            .map_err(|e| file_refusal(e, volume_id, path))?;

        // Return text content as JSON string; binary as base64
        let text = String::from_utf8(content.data.clone())
            .unwrap_or_else(|_| base64_encode(&content.data));

        ok_direct(json!({
            "content": text,
            "content_type": content.content_type,
            "size_bytes": content.data.len(),
        }))
    }

    pub(super) async fn invoke_aegis_file_write(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let (owner, tier) = storage_caller(caller, "aegis.file.write")?;
        let svc = match &self.file_operations_service {
            Some(s) => s,
            None => return not_configured("aegis.file.write", "file operations service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        let volume_id = require_str(args, "volume_id")?;
        let path = require_str(args, "path")?;
        let content = require_str(args, "content")?;
        let vid = parse_volume_id(volume_id)?;

        svc.write_file_for_tier(&vid, &tenant_id, &owner, path, content.as_bytes(), &tier)
            .await
            .map_err(|e| file_refusal(e, volume_id, path))?;

        ok_direct(json!({"success": true}))
    }

    pub(super) async fn invoke_aegis_file_delete(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let (owner, _) = storage_caller(caller, "aegis.file.delete")?;
        let svc = match &self.file_operations_service {
            Some(s) => s,
            None => return not_configured("aegis.file.delete", "file operations service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        let volume_id = require_str(args, "volume_id")?;
        let path = require_str(args, "path")?;
        let vid = parse_volume_id(volume_id)?;

        svc.delete_path(&vid, &tenant_id, &owner, path)
            .await
            .map_err(|e| file_refusal(e, volume_id, path))?;

        ok_direct(json!({"success": true}))
    }

    pub(super) async fn invoke_aegis_file_mkdir(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let (owner, _) = storage_caller(caller, "aegis.file.mkdir")?;
        let svc = match &self.file_operations_service {
            Some(s) => s,
            None => return not_configured("aegis.file.mkdir", "file operations service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        let volume_id = require_str(args, "volume_id")?;
        let path = require_str(args, "path")?;
        let vid = parse_volume_id(volume_id)?;

        svc.create_directory(&vid, &tenant_id, &owner, path)
            .await
            .map_err(|e| file_refusal(e, volume_id, path))?;

        ok_direct(json!({"success": true}))
    }

    // ========================================================================
    // Volume operations (aegis.volume.*)
    // ========================================================================

    pub(super) async fn invoke_aegis_volume_create(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let (owner, tier) = storage_caller(caller, "aegis.volume.create")?;
        let svc = match &self.user_volume_service {
            Some(s) => s,
            None => return not_configured("aegis.volume.create", "user volume service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let label = require_str(args, "label")?;
        let size_limit_bytes = require_i64(args, "size_limit_bytes")? as u64;

        let cmd = crate::application::volume_manager::CreateUserVolumeCommand {
            tenant_id,
            owner_user_id: owner,
            label: label.to_string(),
            size_limit_bytes,
            zaru_tier: tier,
        };

        let vol = svc
            .create_volume(cmd)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(json!({
            "id": vol.id.to_string(),
            "name": vol.name,
            "status": format!("{:?}", vol.status),
            "size_limit_bytes": vol.size_limit_bytes,
            "created_at": vol.created_at,
        }))
    }

    pub(super) async fn invoke_aegis_volume_list(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let (owner, _) = storage_caller(caller, "aegis.volume.list")?;
        let svc = match &self.user_volume_service {
            Some(s) => s,
            None => return not_configured("aegis.volume.list", "user volume service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;

        let vols = svc
            .list_volumes_with_usage(&tenant_id, &owner)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(vols.iter().map(listed_volume).collect())
    }

    pub(super) async fn invoke_aegis_volume_delete(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let (owner, _) = storage_caller(caller, "aegis.volume.delete")?;
        let svc = match &self.user_volume_service {
            Some(s) => s,
            None => return not_configured("aegis.volume.delete", "user volume service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        let volume_id = require_str(args, "volume_id")?;
        let vid = parse_volume_id(volume_id)?;

        svc.owned_volume(&tenant_id, &owner, &vid)
            .await
            .map_err(IntoRefusal::into_refusal)?;
        let deletion = svc
            .delete_volume(&vid, &owner)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(deletion.answer())
    }

    pub(super) async fn invoke_aegis_volume_quota(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let (owner, tier) = storage_caller(caller, "aegis.volume.quota")?;
        let svc = match &self.user_volume_service {
            Some(s) => s,
            None => return not_configured("aegis.volume.quota", "user volume service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;

        let reading = svc
            .get_quota_reading(&tenant_id, &owner, &tier)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(quota_answer(&reading))
    }

    // ========================================================================
    // Git operations (aegis.git.*)
    // ========================================================================

    /// Clone a repository for the call's person. Inside a run a credential
    /// is one the run's `contexts` chose for GitHub, checked before anything
    /// is made; a call whose execution has no record is its person's own.
    pub(super) async fn invoke_aegis_git_clone(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> ToolResult {
        let svc = match &self.git_repo_service {
            Some(s) => s,
            None => return not_configured("aegis.git.clone", "git repo service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let repo_url = require_str(args, "repo_url")?;
        let label = require_str(args, "label")?;
        let git_ref = clone_git_ref(args)?;
        let owner = user_sub(caller);
        let tier = user_tier(caller);

        let credential_binding_id = args
            .get("credential_binding_id")
            .and_then(|v| v.as_str())
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .map(crate::domain::credential::CredentialBindingId);
        let credential_binding_id = match credential_binding_id {
            None => None,
            Some(named) => Some(match self.execution_record(execution_id).await? {
                None => named,
                Some(execution) => {
                    let github = super::facade::as_held_at_answer(
                        execution_id,
                        self.remote_tool_former_names
                            .execution_contexts(execution.input.contexts()),
                    )
                    .server(crate::application::git_repo_service::GITHUB_PROVIDER);
                    svc.credential_for_run_clone(named, &tenant_id, &owner, &github)
                        .await
                        .map_err(|e| match e {
                            RunRepositoryError::Refused(sentence) => {
                                SealSessionError::InvalidArguments(sentence)
                            }
                            RunRepositoryError::Failed(e) => e.into_refusal(),
                        })?
                }
            }),
        };

        let sparse_paths = args.get("sparse_paths").and_then(|v| {
            v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(String::from))
                    .collect::<Vec<String>>()
            })
        });

        let auto_refresh = args
            .get("auto_refresh")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let shallow = args
            .get("shallow")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let ssh_host_keys: Vec<String> = args
            .get("ssh_host_keys")
            .and_then(|v| v.as_array())
            .map(|keys| {
                keys.iter()
                    .filter_map(|k| k.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        let cmd = crate::application::git_repo_service::CreateGitRepoCommand {
            tenant_id,
            owner,
            zaru_tier: tier,
            credential_binding_id,
            repo_url: repo_url.into(),
            git_ref,
            sparse_paths,
            label: label.to_string(),
            auto_refresh,
            shallow,
            ssh_host_keys,
            note: args
                .get("note")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        };

        // The clone goes on in a task of its own.
        let (binding, _clone) = svc
            .create_and_clone(cmd)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(redacted_binding(&binding))
    }

    pub(super) async fn invoke_aegis_git_list(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let svc = match &self.git_repo_service {
            Some(s) => s,
            None => return not_configured("aegis.git.list", "git repo service"),
        };
        let owner = user_sub(caller);
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;

        let bindings = svc
            .list_bindings(&tenant_id, &owner)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        let items: Vec<Value> = bindings.iter().map(redacted_binding).collect();
        ok_direct(json!(items))
    }

    pub(super) async fn invoke_aegis_git_status(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> ToolResult {
        let svc = match &self.git_repo_service {
            Some(s) => s,
            None => return not_configured("aegis.git.status", "git repo service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let owner = user_sub(caller);
        if let Some(run) = self.run_of_git_call(execution_id).await? {
            let (label, bid, branch) = self.run_repository(&run, args, &tenant_id, &owner).await?;
            let tree = svc
                .status_for_run(run.run, &bid, &tenant_id, &owner)
                .await
                .map_err(IntoRefusal::into_refusal)?;
            return ok_direct(json!({
                "repository": label,
                "branch": branch,
                "status": if tree.clean { "clean" } else { "changed" },
                "last_commit_sha": tree.head,
            }));
        }
        let binding_id = require_str(args, "binding_id")?;
        let bid = parse_binding_id(binding_id)?;

        let binding = svc
            .get_binding(&bid, &tenant_id, &owner)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(redacted_binding(&binding))
    }

    pub(super) async fn invoke_aegis_git_refresh(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let svc = match &self.git_repo_service {
            Some(s) => s,
            None => return not_configured("aegis.git.refresh", "git repo service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let binding_id = require_str(args, "binding_id")?;
        let owner = user_sub(caller);
        let bid = parse_binding_id(binding_id)?;

        svc.refresh_repo(&bid, &tenant_id, &owner)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(json!({"success": true}))
    }

    pub(super) async fn invoke_aegis_git_delete(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let svc = match &self.git_repo_service {
            Some(s) => s,
            None => return not_configured("aegis.git.delete", "git repo service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let binding_id = require_str(args, "binding_id")?;
        let owner = user_sub(caller);
        let bid = parse_binding_id(binding_id)?;

        let deletion = svc
            .delete_binding(&bid, &tenant_id, &owner)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(repository_deletion_answer(deletion))
    }

    pub(super) async fn invoke_aegis_git_commit(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> ToolResult {
        let svc = match &self.git_repo_service {
            Some(s) => s,
            None => return not_configured("aegis.git.commit", "git repo service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let owner = user_sub(caller);
        if let Some(run) = self.run_of_git_call(execution_id).await? {
            let (label, bid, branch) = self.run_repository(&run, args, &tenant_id, &owner).await?;
            let message = require_str(args, "message")?;
            // The run's person, as stored in its entry when its repositories
            // were prepared; else the platform's author, as before (AEGIS
            // ADR-136 G5d).
            let (author_name, author_email) = match run
                .entries
                .iter()
                .find(|entry| entry.binding_id == bid)
                .and_then(|entry| entry.author.clone())
            {
                Some(author) => (author.name, author.email),
                None => commit_author(caller),
            };
            let commit_sha = svc
                .commit_for_run(
                    run.run,
                    &bid,
                    &tenant_id,
                    &owner,
                    message,
                    &author_name,
                    &author_email,
                )
                .await
                .map_err(IntoRefusal::into_refusal)?;
            self.event_bus.publish_execution_event(
                crate::domain::events::ExecutionEvent::RepositoryCommitted {
                    execution_id,
                    agent_id: run.agent_id,
                    label,
                    branch,
                    commit_sha: commit_sha.clone(),
                    author: author_name,
                    committed_at: chrono::Utc::now(),
                },
            );
            return ok_direct(json!({"commit_sha": commit_sha}));
        }
        let binding_id = require_str(args, "binding_id")?;
        let message = require_str(args, "message")?;
        let bid = parse_binding_id(binding_id)?;
        let (author_name, author_email) = commit_author(caller);

        let commit_sha = svc
            .commit(
                &bid,
                &tenant_id,
                &owner,
                message,
                &author_name,
                &author_email,
            )
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(json!({"commit_sha": commit_sha}))
    }

    /// Write what a push of `args`' repository would send into `args`, over
    /// any the caller gave, before the gate stores the call: the
    /// repository's label and URL, `origin`, the only remote a push goes to,
    /// the branch, its commits and the last one,
    /// which the approved push sends and no other (AEGIS ADR-151). Inside a
    /// run the commits are those since the run began, counted from the
    /// commit the run's own record names; outside one, those the tree's
    /// record of its origin does not have.
    pub(super) async fn show_commits_to_push(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Result<(), SealSessionError> {
        let Some(svc) = &self.git_repo_service else {
            return Ok(());
        };
        // The tenant the push acts in, resolved as the push does.
        let tenant_id = Self::enforce_tenant_arg(&mut args.clone(), scope)?;
        let owner = user_sub(caller);
        let (run, bid, branch, since) = match self.run_of_git_call(execution_id).await? {
            Some(run) => {
                let (_, bid, branch) = self.run_repository(&run, args, &tenant_id, &owner).await?;
                let since = run
                    .entries
                    .iter()
                    .find(|entry| entry.binding_id == bid)
                    .and_then(|entry| entry.started_from.clone());
                (Some(run.run), bid, Some(branch), since)
            }
            None => {
                let remote = args.get("remote").and_then(Value::as_str);
                if remote.is_some_and(|remote| remote != "origin") {
                    let refusal = PUSH_FROM_A_VOLUME_GOES_TO_ORIGIN.to_string();
                    return Err(GitRepoError::GitFailed(refusal).into_refusal());
                }
                let bid = parse_binding_id(require_str(args, "binding_id")?)?;
                let branch = args.get("ref").and_then(Value::as_str).map(str::to_string);
                (None, bid, branch, None)
            }
        };
        let push = svc
            .commits_to_push(
                run,
                &bid,
                &tenant_id,
                &owner,
                branch.as_deref(),
                since.as_deref(),
            )
            .await
            .map_err(IntoRefusal::into_refusal)?;
        let commits = commits_shown(&push.commits, since.is_some());
        if let Some(map) = args.as_object_mut() {
            map.insert("repository".to_string(), json!(push.label));
            map.insert("remote_url".to_string(), json!(push.remote_url));
            map.insert("remote".to_string(), json!("origin"));
            map.insert("branch".to_string(), json!(push.commits.branch));
            map.insert("commits".to_string(), json!(commits));
            map.insert("head".to_string(), json!(push.commits.head));
        }
        Ok(())
    }

    pub(super) async fn invoke_aegis_git_push(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> ToolResult {
        let svc = match &self.git_repo_service {
            Some(s) => s,
            None => return not_configured("aegis.git.push", "git repo service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let owner = user_sub(caller);
        // The last commit a gated push's card showed: this one goes, or none
        // (AEGIS ADR-151).
        let shown = args.get("head").and_then(Value::as_str);
        if shown.is_none() && self.tool_router.requires_approval(PUSH_TOOL) {
            return Err(GitRepoError::ChangedSinceShown.into_refusal());
        }
        if let Some(run) = self.run_of_git_call(execution_id).await? {
            // Only the work branch goes, to origin: no ref or remote is read
            // (AEGIS ADR-136 G8, G7a).
            let (label, bid, branch) = self.run_repository(&run, args, &tenant_id, &owner).await?;
            let pushed = match shown {
                Some(head) => {
                    svc.push_shown(
                        Some(run.run),
                        &bid,
                        &tenant_id,
                        &owner,
                        Some("origin"),
                        &branch,
                        head,
                    )
                    .await
                }
                None => {
                    svc.push_for_run(run.run, &bid, &tenant_id, &owner, &branch)
                        .await
                }
            }
            .map_err(IntoRefusal::into_refusal)?;
            self.event_bus.publish_execution_event(
                crate::domain::events::ExecutionEvent::RepositoryPushed {
                    execution_id,
                    agent_id: run.agent_id,
                    label,
                    branch: pushed.branch.clone(),
                    remote_url: crate::domain::secrets::RedactedUrl::new(&pushed.remote_url),
                    remote_used: pushed.remote_used,
                    branch_url: crate::domain::secrets::RedactedUrl::new(&pushed.branch_url),
                    pushed_at: chrono::Utc::now(),
                },
            );
            return ok_direct(json!({
                "branch": pushed.branch,
                "remote_url": pushed.remote_url,
            }));
        }
        let binding_id = require_str(args, "binding_id")?;
        let bid = parse_binding_id(binding_id)?;

        let remote = args.get("remote").and_then(|v| v.as_str());
        let ref_name = args.get("ref").and_then(|v| v.as_str());

        let pushed = match shown {
            Some(head) => {
                let branch = require_str(args, "branch")?;
                svc.push_shown(None, &bid, &tenant_id, &owner, remote, branch, head)
                    .await
                    .map(|_| ())
            }
            None => svc.push(&bid, &tenant_id, &owner, remote, ref_name).await,
        };
        pushed.map_err(IntoRefusal::into_refusal)?;

        ok_direct(json!({"success": true}))
    }

    pub(super) async fn invoke_aegis_git_diff(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> ToolResult {
        let svc = match &self.git_repo_service {
            Some(s) => s,
            None => return not_configured("aegis.git.diff", "git repo service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let owner = user_sub(caller);
        let staged = args
            .get("staged")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if let Some(run) = self.run_of_git_call(execution_id).await? {
            let (_, bid, _) = self.run_repository(&run, args, &tenant_id, &owner).await?;
            let diff_text = svc
                .diff_for_run(run.run, &bid, &tenant_id, &owner, staged)
                .await
                .map_err(IntoRefusal::into_refusal)?;
            return ok_direct(json!({"diff": diff_text}));
        }
        let binding_id = require_str(args, "binding_id")?;
        let bid = parse_binding_id(binding_id)?;

        let diff_text = svc
            .diff(&bid, &tenant_id, &owner, staged)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(json!({"diff": diff_text}))
    }

    /// The run a git call is made in, when its execution has a record
    /// (AEGIS ADR-136 G7, G7a): the run (its root's workflow execution, or
    /// its root agent execution), the calling agent, and the repositories
    /// the run was given. A call with no execution record is the
    /// companion's, outside any run. A record that cannot be read refuses
    /// the call; it is never the companion's (aegis-architecture ITEM-316).
    async fn run_of_git_call(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Result<Option<RunGitCall>, SealSessionError> {
        let Some(execution) = self.execution_record(execution_id).await? else {
            return Ok(None);
        };
        let above = self
            .execution_service
            .executions_above(&execution)
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!("{RUN_RECORD_UNREADABLE}: {e}"))
            })?;
        let run = execution.run_below(&above);
        let entries = execution
            .input
            .input
            .get(crate::domain::git_repo::REPOSITORIES_INPUT_KEY)
            .and_then(|value| crate::domain::git_repo::parse_run_repositories(value).ok())
            .unwrap_or_default();
        Ok(Some(RunGitCall {
            run,
            agent_id: execution.agent_id,
            entries,
        }))
    }

    /// The binding the run mounted at the label `repository` names, with the
    /// label and the run's work branch; never an id the model typed (AEGIS
    /// ADR-136 G7, G7a). A call naming no label (absent or empty) takes the
    /// run's repository when the run holds exactly one, and is refused with
    /// the run's labels when it holds several (AEGIS ADR-141's Update of
    /// 2026-10-15, `git-tools-default-to-the-runs-one-repository`).
    async fn run_repository(
        &self,
        run: &RunGitCall,
        args: &Value,
        tenant_id: &crate::domain::tenant::TenantId,
        owner: &str,
    ) -> Result<(String, crate::domain::git_repo::GitRepoBindingId, String), SealSessionError> {
        let label = args
            .get("repository")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let branch_of = |entry: &crate::domain::git_repo::RunRepository| {
            entry
                .branch
                .clone()
                .unwrap_or_else(|| crate::domain::git_repo::default_work_branch(run.run))
        };
        // With no label named, the run's repositories whose bindings resolve,
        // in the run's order.
        let mut held = Vec::new();
        if let Some(svc) = &self.git_repo_service {
            for entry in &run.entries {
                let Ok(binding) = svc.get_binding(&entry.binding_id, tenant_id, owner).await else {
                    continue;
                };
                if label.is_empty() {
                    held.push((binding, entry));
                } else if binding.label == label {
                    return Ok((label, binding.id, branch_of(entry)));
                }
            }
        }
        match held.as_slice() {
            [(binding, entry)] => return Ok((binding.label.clone(), binding.id, branch_of(entry))),
            [_, _, ..] => {
                let labels: Vec<&str> = held.iter().map(|(b, _)| b.label.as_str()).collect();
                return Err(SealSessionError::InvalidArguments(format!(
                    "name one of this run's repositories by its label: {}",
                    labels.join(", ")
                )));
            }
            [] => {}
        }
        Err(SealSessionError::InvalidArguments(format!(
            "repository '{label}' is not one of this run's repositories"
        )))
    }

    // ========================================================================
    // Script operations (aegis.script.*)
    // ========================================================================

    pub(super) async fn invoke_aegis_script_save(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let svc = match &self.script_service {
            Some(s) => s,
            None => return not_configured("aegis.script.save", "script service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let name = require_str(args, "name")?;
        let code = require_str(args, "code")?;
        let description = args
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let tags = args
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(String::from))
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default();
        let owner = user_sub(caller);
        let tier = user_tier(caller);

        let cmd = crate::application::script_service::CreateScriptCommand {
            tenant_id,
            created_by: owner,
            zaru_tier: tier,
            name: name.to_string(),
            description,
            code: code.to_string(),
            tags,
        };

        let script = svc.create(cmd).await.map_err(IntoRefusal::into_refusal)?;
        ok_direct(script_dto(&script))
    }

    pub(super) async fn invoke_aegis_script_list(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let svc = match &self.script_service {
            Some(s) => s,
            None => return not_configured("aegis.script.list", "script service"),
        };
        let owner = user_sub(caller);
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;

        let tag = args.get("tag").and_then(|v| v.as_str());
        let query = args.get("q").and_then(|v| v.as_str());

        let scripts = svc
            .list_filtered(&tenant_id, &owner, tag, query)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        let items: Vec<Value> = scripts.iter().map(script_dto).collect();
        ok_direct(json!(items))
    }

    pub(super) async fn invoke_aegis_script_get(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let svc = match &self.script_service {
            Some(s) => s,
            None => return not_configured("aegis.script.get", "script service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let id = require_str(args, "id")?;
        let owner = user_sub(caller);
        let script_id = parse_script_id(id)?;

        let script = svc
            .get(&script_id, &tenant_id, &owner)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        let versions = svc
            .list_versions(&script_id, &tenant_id, &owner)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        let mut body = script_dto(&script);
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "versions".to_string(),
                json!(versions
                    .iter()
                    .map(|v| json!({
                        "version": v.version,
                        "updated_at": v.updated_at,
                        "updated_by": v.updated_by,
                    }))
                    .collect::<Vec<_>>()),
            );
        }

        ok_direct(body)
    }

    pub(super) async fn invoke_aegis_script_update(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let svc = match &self.script_service {
            Some(s) => s,
            None => return not_configured("aegis.script.update", "script service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let id = require_str(args, "id")?;
        let name = require_str(args, "name")?;
        let code = require_str(args, "code")?;
        let description = args
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let tags = args
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(String::from))
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default();
        let owner = user_sub(caller);
        let script_id = parse_script_id(id)?;

        let cmd = crate::application::script_service::UpdateScriptCommand {
            name: name.to_string(),
            description,
            code: code.to_string(),
            tags,
        };

        let script = svc
            .update(&script_id, &tenant_id, &owner, cmd)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(script_dto(&script))
    }

    pub(super) async fn invoke_aegis_script_delete(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> ToolResult {
        let svc = match &self.script_service {
            Some(s) => s,
            None => return not_configured("aegis.script.delete", "script service"),
        };
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let id = require_str(args, "id")?;
        let owner = user_sub(caller);
        let script_id = parse_script_id(id)?;

        svc.delete(&script_id, &tenant_id, &owner)
            .await
            .map_err(IntoRefusal::into_refusal)?;

        ok_direct(json!({"success": true}))
    }
}

// ============================================================================
// Helpers
// ============================================================================

fn parse_volume_id(s: &str) -> Result<crate::domain::volume::VolumeId, SealSessionError> {
    let uuid = uuid::Uuid::parse_str(s)
        .map_err(|e| SealSessionError::InvalidArguments(format!("invalid volume_id '{s}': {e}")))?;
    Ok(crate::domain::volume::VolumeId(uuid))
}

/// The ref a clone's `git_ref` names, the default one when none is given. One
/// that cannot be read is refused: the caller named a ref, and another in its
/// place would be cloned without a word.
fn clone_git_ref(args: &Value) -> Result<crate::domain::git_repo::GitRef, SealSessionError> {
    use crate::domain::git_repo::GitRef;
    let named = match args.get("git_ref") {
        None | Some(Value::Null) => return Ok(GitRef::default()),
        Some(named) => named,
    };
    let text = |key: &str| named.get(key).and_then(Value::as_str);
    match (text("kind"), text("value")) {
        (Some("branch"), Some(name)) if !name.trim().is_empty() => {
            Ok(GitRef::Branch(name.to_string()))
        }
        (Some("tag"), Some(name)) if !name.trim().is_empty() => Ok(GitRef::Tag(name.to_string())),
        (Some("commit"), Some(sha)) if !sha.trim().is_empty() => {
            Ok(GitRef::Commit(sha.to_string()))
        }
        _ => Err(SealSessionError::InvalidArguments(
            "'git_ref' cannot be read: it is {\"kind\": \"branch\", \"value\": \"<name>\"}, \
             and 'kind' is \"branch\", \"tag\" or \"commit\"; nothing was cloned"
                .to_string(),
        )),
    }
}

fn parse_binding_id(
    s: &str,
) -> Result<crate::domain::git_repo::GitRepoBindingId, SealSessionError> {
    let uuid = uuid::Uuid::parse_str(s).map_err(|e| {
        SealSessionError::InvalidArguments(format!("invalid binding_id '{s}': {e}"))
    })?;
    Ok(crate::domain::git_repo::GitRepoBindingId(uuid))
}

fn parse_script_id(s: &str) -> Result<crate::domain::script::ScriptId, SealSessionError> {
    let uuid = uuid::Uuid::parse_str(s)
        .map_err(|e| SealSessionError::InvalidArguments(format!("invalid script id '{s}': {e}")))?;
    Ok(crate::domain::script::ScriptId(uuid))
}

/// The view of a binding that the git tools return to an agent. The agent's
/// model provider reads it, so the repository's address is shown by its host
/// and path alone ([`address_for_log`]). Clone, fetch and push take the
/// credential from the stored binding, so an agent never needs it.
///
/// [`address_for_log`]: crate::application::git_clone_executor::address_for_log
fn redacted_binding(b: &crate::domain::git_repo::GitRepoBinding) -> Value {
    json!({
        "id": b.id.0,
        "tenant_id": b.tenant_id,
        "credential_binding_id": b.credential_binding_id.map(|c| c.0),
        "repo_url": crate::application::git_clone_executor::address_for_log(b.repo_url.expose()),
        "git_ref": b.git_ref,
        "sparse_paths": b.sparse_paths,
        "volume_id": b.volume_id.0,
        "label": b.label,
        "mountable": crate::domain::git_repo::is_mountable_label(&b.label),
        "note": b.note,
        "status": b.status,
        "clone_strategy": b.clone_strategy,
        "last_cloned_at": b.last_cloned_at,
        "last_commit_sha": b.last_commit_sha,
        "auto_refresh": b.auto_refresh,
        // Audit 002 §4.37.13 — `webhook_secret` is transient (cleartext is
        // never stored). Probe the persisted ciphertext column instead.
        "webhook_secret_set": b.webhook_secret_ciphertext.is_some(),
        "created_at": b.created_at,
        "updated_at": b.updated_at,
    })
}

fn script_dto(s: &crate::domain::script::Script) -> Value {
    json!({
        "id": s.id.0,
        "tenant_id": s.tenant_id,
        "created_by": s.created_by,
        "name": s.name,
        "description": s.description,
        "code": s.code,
        "tags": s.tags,
        "visibility": s.visibility.as_str(),
        "version": s.version,
        "created_at": s.created_at,
        "updated_at": s.updated_at,
    })
}

fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

// ============================================================================
// The workflow interpreter's repository steps (AEGIS ADR-141 F5, F8)
// ============================================================================

/// The security context a workflow's landing is stored at the approval gate
/// under: the interpreter's call carries none of an agent's, and the
/// context an identity-less interpreter call runs under elsewhere is this.
/// The workflow step a run's gated call is, as the worker named it: the
/// state it claims, the step's action and its arguments' names (`None`
/// for a repository action, whose call carries no arguments). Set for the
/// whole of one RunRepositoryAction or RunHostAction call; a call made
/// outside one has none, and asks.
#[derive(Debug, Clone)]
pub struct RunStep {
    pub state: Option<String>,
    pub action: String,
    pub arg_keys: Option<Vec<String>>,
}

tokio::task_local! {
    pub static RUN_STEP: RunStep;
}

pub(super) const LANDING_SECURITY_CONTEXT: &str = "aegis-system-operator";

/// How often a landing waiting at the gate reads its request's answer.
const LANDING_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// The repository a workflow run holds, as its steps act on it: its first,
/// as the blackboard names it (AEGIS ADR-141 F3).
struct WorkflowRunRepository {
    run: uuid::Uuid,
    person: String,
    binding_id: crate::domain::git_repo::GitRepoBindingId,
    branch: String,
    git_ref: String,
    /// The binding's ref as it was bound: a landing goes only to a branch.
    binding_ref: crate::domain::git_repo::GitRef,
    author: Option<crate::domain::git_repo::RunAuthor>,
    /// The commit the run's preparation left the work branch at.
    started_from: Option<String>,
}

/// The sentence a repository step answers for a refusal of the git path,
/// or `None` for a failure.
fn step_sentence(e: &GitRepoError) -> Option<String> {
    match e {
        GitRepoError::NothingToCommit
        | GitRepoError::RemoteAhead { .. }
        | GitRepoError::ChangedSinceShown
        | GitRepoError::RefAhead { .. }
        | GitRepoError::NotABranch { .. }
        | GitRepoError::HeldByRun { .. }
        | GitRepoError::DoneThenRemoved(_)
        | GitRepoError::CredentialNotYours
        | GitRepoError::GitHubCredentialElsewhere
        | GitRepoError::CredentialInAnotherWorkspace
        | GitRepoError::BindingBusy(_)
        | GitRepoError::NotUsableNow
        | GitRepoError::NotYetImplemented(_) => Some(e.to_string()),
        GitRepoError::GitFailed(text)
            if text.contains(crate::application::git_clone_executor::DIFF_TOO_LARGE) =>
        {
            Some(crate::application::git_clone_executor::DIFF_TOO_LARGE.to_string())
        }
        _ => None,
    }
}

/// What a workflow's landing at the approval gate came to (AEGIS ADR-141
/// F8, ADR-147 C5).
pub(super) enum GatedLanding {
    /// The landing ran, ungated, allowed or approved: what it answered.
    Landed(Value),
    /// The person did not approve it: the gate's sentence; nothing landed.
    NotApproved(String),
}

impl ToolInvocationService {
    /// The repository the workflow run `run` holds, read from its record in
    /// `tenant_id`; `Err` of `Ok` a refusal's sentence.
    async fn workflow_run_repository(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
    ) -> Result<Result<WorkflowRunRepository, String>, RepositoryActionError> {
        let executions =
            self.workflow_execution_repo
                .as_ref()
                .ok_or(RepositoryActionError::NotConfigured(
                    "the workflow execution store",
                ))?;
        let svc = self
            .git_repo_service
            .as_ref()
            .ok_or(RepositoryActionError::NotConfigured(
                "the git repository service",
            ))?;
        let execution = executions
            .find_by_id_for_tenant(tenant_id, crate::domain::execution::ExecutionId(run))
            .await
            .map_err(|e| RepositoryActionError::Failed(e.to_string()))?
            .ok_or(RepositoryActionError::RunNotFound(run))?;
        let entries = match execution
            .input
            .get(crate::domain::git_repo::REPOSITORIES_INPUT_KEY)
        {
            None => Vec::new(),
            Some(value) => match crate::domain::git_repo::parse_run_repositories(value) {
                Ok(entries) => entries,
                Err(sentence) => return Ok(Err(sentence.to_string())),
            },
        };
        let Some(entry) = entries.into_iter().next() else {
            return Ok(Err(RUN_HOLDS_NO_REPOSITORY.to_string()));
        };
        let person = execution.initiating_user_sub.clone().unwrap_or_default();
        let binding = match svc.get_binding(&entry.binding_id, tenant_id, &person).await {
            Ok(binding) => binding,
            Err(GitRepoError::BindingNotFound | GitRepoError::NotOwned) => {
                return Ok(Err(RUN_HOLDS_NO_REPOSITORY.to_string()))
            }
            Err(e) => return Err(RepositoryActionError::Failed(e.to_string())),
        };
        // A run is given only a cloned repository, whose ref has a name.
        let git_ref = binding.git_ref.name().unwrap_or_default().to_string();
        Ok(Ok(WorkflowRunRepository {
            run,
            person,
            binding_id: binding.id,
            branch: entry
                .branch
                .unwrap_or_else(|| crate::domain::git_repo::default_work_branch(run)),
            git_ref,
            binding_ref: binding.git_ref.clone(),
            author: entry.author,
            started_from: entry.started_from,
        }))
    }

    /// One of the workflow interpreter's own repository steps on the
    /// repository the workflow run `run` holds (AEGIS ADR-141 F5): `diff`
    /// (unstaged changes, as `aegis.git.diff` answers them), `commit` (every
    /// change on the work branch, as the run's person) or `land` (through
    /// the person's approval, F8). A refusal answers its sentence; a run
    /// holding no repository answers "this run holds no repository".
    /// Run one of a workflow's repository actions, as the step of the run's
    /// state `state` (the worker's claim, checked at the approval gate).
    pub async fn run_repository_action(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        state: Option<&str>,
        action: &str,
        message: Option<&str>,
    ) -> Result<RepositoryActionAnswer, RepositoryActionError> {
        // The wire names three repository actions shorter than the
        // manifest does.
        let manifest_action = match action {
            "diff" => "repository_diff",
            "commit" => "repository_commit",
            "land" => "repository_land",
            other => other,
        };
        RUN_STEP
            .scope(
                RunStep {
                    state: state.map(str::to_string),
                    action: manifest_action.to_string(),
                    arg_keys: None,
                },
                self.repository_action_of_step(tenant_id, run, action, message),
            )
            .await
    }

    async fn repository_action_of_step(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        action: &str,
        message: Option<&str>,
    ) -> Result<RepositoryActionAnswer, RepositoryActionError> {
        // AEGIS ADR-147 C3: carbon-forge's steps on the run's Carbon Forge
        // tree ride the same step, as do the cut, the render and the push of
        // AEGIS ADR-149 C1, C2, and an alert raised or resolved in its
        // workspace (Carbon Forge ADR-0228 D5).
        if matches!(
            action,
            "tree_diff"
                | "tree_write"
                | "drift_report"
                | "tree_land"
                | "tree_cut"
                | "archive_render"
                | "archive_push"
                | "archive_deploy_wait"
                | "alert_raise"
                | "alert_resolve"
                | "alert_heartbeat"
        ) {
            return self.run_tree_action(tenant_id, run, action, message).await;
        }
        if !matches!(action, "diff" | "commit" | "land") {
            return Err(RepositoryActionError::UnknownAction(action.to_string()));
        }
        let repository = match self.workflow_run_repository(tenant_id, run).await? {
            Ok(repository) => repository,
            Err(sentence) => return Ok(RepositoryActionAnswer::refused(sentence)),
        };
        let svc = self
            .git_repo_service
            .as_ref()
            .ok_or(RepositoryActionError::NotConfigured(
                "the git repository service",
            ))?;
        let answer = RepositoryActionAnswer {
            branch: repository.branch.clone(),
            git_ref: repository.git_ref.clone(),
            ..RepositoryActionAnswer::default()
        };
        let refused_or_failed =
            |e: GitRepoError, answer: RepositoryActionAnswer| match step_sentence(&e) {
                Some(sentence) => Ok(RepositoryActionAnswer {
                    sentence: Some(sentence),
                    ..answer
                }),
                None => Err(RepositoryActionError::Failed(e.to_string())),
            };
        match action {
            "diff" => match svc
                .diff_for_run(
                    repository.run,
                    &repository.binding_id,
                    tenant_id,
                    &repository.person,
                    false,
                )
                .await
            {
                Ok(diff) => Ok(RepositoryActionAnswer {
                    diff: Some(diff),
                    ..answer
                }),
                Err(e) => refused_or_failed(e, answer),
            },
            "commit" => {
                let message = message
                    .filter(|m| !m.trim().is_empty())
                    .ok_or(RepositoryActionError::NoMessage)?;
                let (author_name, author_email) = match &repository.author {
                    Some(author) => (author.name.clone(), author.email.clone()),
                    None => commit_author(None),
                };
                match svc
                    .commit_for_run(
                        repository.run,
                        &repository.binding_id,
                        tenant_id,
                        &repository.person,
                        message,
                        &author_name,
                        &author_email,
                    )
                    .await
                {
                    Ok(commit_sha) => Ok(RepositoryActionAnswer {
                        commit_sha: Some(commit_sha),
                        ..answer
                    }),
                    Err(e) => refused_or_failed(e, answer),
                }
            }
            _ => self.land_through_gate(tenant_id, repository, answer).await,
        }
    }

    /// A workflow's landing (AEGIS ADR-141 F8): a ref that is not a branch
    /// refused before anything; the call `aegis.git.land` asked of the run's
    /// person at the approval gate, in the run's own execution, as
    /// `aegis.git.push` is; answered with what the landing returned once the
    /// person approved, or the gate's refusal when they did not, nothing
    /// pushed.
    async fn land_through_gate(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        repository: WorkflowRunRepository,
        answer: RepositoryActionAnswer,
    ) -> Result<RepositoryActionAnswer, RepositoryActionError> {
        if let Err(e) = crate::application::git_repo_service::landing_ref(&repository.binding_ref) {
            return Ok(RepositoryActionAnswer {
                sentence: Some(e.to_string()),
                ..answer
            });
        }
        let execution_id = crate::domain::execution::ExecutionId(repository.run);
        // ITEM-370: the commits that land and where, for the person to read;
        // the landing lands these and no other.
        let svc = self
            .git_repo_service
            .as_ref()
            .ok_or(RepositoryActionError::NotConfigured(
                "the git repository service",
            ))?;
        let lands = match svc
            .commits_to_push(
                Some(repository.run),
                &repository.binding_id,
                tenant_id,
                &repository.person,
                Some(&repository.branch),
                repository.started_from.as_deref(),
            )
            .await
        {
            Ok(lands) => lands,
            Err(e) => {
                return match step_sentence(&e) {
                    Some(sentence) => Ok(RepositoryActionAnswer {
                        sentence: Some(sentence),
                        ..answer
                    }),
                    None => Err(RepositoryActionError::Failed(e.to_string())),
                }
            }
        };
        let arguments = json!({
            "repository": lands.label,
            "remote_url": lands.remote_url,
            "branch": lands.commits.branch,
            "into": repository.git_ref,
            "commits": commits_shown(&lands.commits, repository.started_from.is_some()),
            "head": lands.commits.head,
        });
        let landed = match self
            .land_at_gate(
                tenant_id,
                execution_id,
                &repository.person,
                crate::infrastructure::tool_router::LAND_TOOL,
                arguments.clone(),
                || {
                    self.land_for_interpreter(
                        tenant_id,
                        execution_id,
                        &repository.person,
                        &arguments,
                    )
                },
            )
            .await?
        {
            GatedLanding::Landed(landed) => landed,
            GatedLanding::NotApproved(sentence) => {
                return Ok(RepositoryActionAnswer {
                    sentence: Some(sentence),
                    ..answer
                })
            }
        };
        Ok(RepositoryActionAnswer {
            commit_sha: landed
                .get("commit_sha")
                .and_then(Value::as_str)
                .map(str::to_string),
            sentence: landed
                .get("sentence")
                .and_then(Value::as_str)
                .map(str::to_string),
            ..answer
        })
    }

    /// A workflow's own landing step at the approval gate (AEGIS ADR-141
    /// F8, ADR-147 C5): the call `tool` with `arguments` asked of the run's
    /// person `person` in the run's own execution `execution_id`; `land` run
    /// at once when the node has no gate or the tool is not gated, or the
    /// gate allowed it by the person's standing choice; else waited for until
    /// the person answers, the approved call then run by the gate. Answers
    /// what the landing returned, or the gate's refusal's sentence when the
    /// person did not approve, nothing landed.
    /// The profile a run carries (AEGIS ADR-140 D6): a workflow run's
    /// stored input's, else an agent execution's record's; none when its
    /// record names none or cannot be read.
    /// How the run's registered manifest version decides this step's call
    /// of `tool` (AEGIS ADR-164, Update of 2026-12-16, item 3). The step's
    /// state name is the worker's claim, so it decides `unattended` only
    /// when the run's own tenant registered the version and the named state
    /// is an Action of the step's action with the step's arguments; anything
    /// else is `ask`, logged when the state does not match. Never none: a
    /// run's call never rides a person's standing choice.
    pub(super) async fn run_approval_of_step(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        tool: &str,
    ) -> crate::application::tool_approval_service::RunApproval {
        use crate::application::tool_approval_service::RunApproval;
        use crate::domain::workflow::StepApproval;

        let step = RUN_STEP.try_with(Clone::clone).ok();
        let run = match self.workflow_execution_repo.as_ref() {
            Some(runs) => runs
                .find_by_id_for_tenant(tenant_id, execution_id)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let workflow = match (run.as_ref(), self.workflow_repository.as_ref()) {
            (Some(run), Some(workflows)) => workflows
                .find_by_id_for_tenant(tenant_id, run.workflow_id)
                .await
                .ok()
                .flatten(),
            _ => None,
        };
        let Some(workflow) = workflow else {
            return RunApproval {
                approval: StepApproval::Ask,
                workflow_id: run
                    .map(|run| run.workflow_id.to_string())
                    .unwrap_or_default(),
                version: String::new(),
            };
        };
        let mut approval = RunApproval {
            approval: StepApproval::Ask,
            workflow_id: workflow.id.to_string(),
            version: workflow.metadata.version.clone().unwrap_or_default(),
        };
        // A global workflow's version was registered by the platform, not by
        // this tenant: no one here consented to it running unattended.
        if &workflow.tenant_id != tenant_id {
            return approval;
        }
        let Some(step) = step else {
            return approval;
        };
        let Some(state) = step.state.as_deref() else {
            tracing::warn!(
                execution_id = %execution_id,
                tool_name = %tool,
                action = %step.action,
                "A workflow step named no state: its call asks"
            );
            return approval;
        };
        let keys: Option<Vec<&str>> = step
            .arg_keys
            .as_ref()
            .map(|keys| keys.iter().map(String::as_str).collect());
        if !workflow.step_matches(state, &step.action, keys.as_deref()) {
            tracing::warn!(
                execution_id = %execution_id,
                state = %state,
                tool_name = %tool,
                action = %step.action,
                "A workflow step named a state that is not this call's Action in its run's manifest: its call asks"
            );
            return approval;
        }
        approval.approval = workflow.approval_of_matched_step(state);
        // The version's registration consents to what it fixes. What a run
        // fills in of a root step is consented to in a team only when the
        // owner, an admin or landed files chose it (ADR-164, zaru Q-127).
        if approval.approval == StepApproval::Unattended
            && workflow.run_fills_in_root_step(state)
            && !self.input_needs_no_answer(tenant_id, run.as_ref()).await
        {
            tracing::info!(
                execution_id = %execution_id,
                state = %state,
                tool_name = %tool,
                "An unattended root step the run fills in asks: neither the owner, an admin nor landed files chose its input"
            );
            approval.approval = StepApproval::Ask;
        }
        if approval.approval == StepApproval::Unattended && workflow.run_chooses_app_apply(state) {
            tracing::info!(
                execution_id = %execution_id,
                state = %state,
                tool_name = %tool,
                "An unattended apply asks: its run names the state or the connection"
            );
            approval.approval = StepApproval::Ask;
        }
        approval
    }

    /// How an agent's call of `tool` is decided when the agent runs as an
    /// Agent state of a workflow run: by the run's registered manifest
    /// version's `spec.approvals` (AEGIS ADR-164, Update of 2026-12-16, item
    /// 3). `None` for an execution no workflow run started, which a person's
    /// standing choice still decides.
    pub(super) async fn run_approval_of_agent_call(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        tool: &str,
    ) -> Option<crate::application::tool_approval_service::RunApproval> {
        use crate::application::tool_approval_service::RunApproval;
        use crate::domain::workflow::StepApproval;

        let execution = match self
            .execution_service
            .find_execution_unscoped(execution_id)
            .await
        {
            Ok(Some(execution)) => execution,
            Ok(None) => return None,
            // A record that cannot be read is asked of its person, with no
            // standing choice applied (aegis-architecture ITEM-316).
            Err(_) => {
                return Some(RunApproval {
                    approval: StepApproval::Ask,
                    workflow_id: String::new(),
                    version: String::new(),
                })
            }
        };
        let run = crate::domain::execution::ExecutionId(execution.input.workflow_execution_id?);
        let mut approval = RunApproval {
            approval: StepApproval::Ask,
            workflow_id: String::new(),
            version: String::new(),
        };
        let found = match self.workflow_execution_repo.as_ref() {
            Some(runs) => runs
                .find_by_id_for_tenant(tenant_id, run)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let Some(found) = found else {
            return Some(approval);
        };
        approval.workflow_id = found.workflow_id.to_string();
        let workflow = match self.workflow_repository.as_ref() {
            Some(workflows) => workflows
                .find_by_id_for_tenant(tenant_id, found.workflow_id)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let Some(workflow) = workflow else {
            return Some(approval);
        };
        approval.version = workflow.metadata.version.clone().unwrap_or_default();
        // A global workflow's version was registered by the platform, not by
        // this tenant: no one here consented to it running unattended.
        if &workflow.tenant_id == tenant_id {
            approval.approval = workflow.approval_of_tool(tool);
            if approval.approval == StepApproval::Unattended
                && crate::domain::workflow::is_an_agents_root_call(
                    tool,
                    found.workload_initiator.is_some(),
                )
                && !self.input_needs_no_answer(tenant_id, Some(&found)).await
            {
                approval.approval = StepApproval::Ask;
            }
        }
        Some(approval)
    }

    /// Whether a root step `run` fills in asks no one. Outside a team it never
    /// asks: only a team has members who are not its managers. In a team it
    /// asks no one when what the run fills in was chosen by the team's owner
    /// or an admin now, themselves or through a schedule or a webhook of
    /// theirs, or by landed files a CI run started from by itself. A run that
    /// cannot be read, or does not say, needs an answer there.
    async fn input_needs_no_answer(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: Option<&crate::domain::workflow::WorkflowExecution>,
    ) -> bool {
        use crate::domain::workflow::InputChooser;
        if !tenant_id.is_team() {
            return true;
        }
        match run.map(|run| run.input_chooser()) {
            Some(InputChooser::LandedFiles) => true,
            Some(InputChooser::Person(person)) => match &self.tool_approval_service {
                Some(approvals) => approvals.is_approver(tenant_id, person).await,
                None => false,
            },
            Some(InputChooser::Unknown) | None => false,
        }
    }

    /// Whether the call `execution_id` makes comes from a workflow run, or an
    /// agent started on its own, whose record does not say who chose its
    /// input: from the run's own agent, or from an execution under either. A
    /// run that is not found does not say; a record that cannot be read
    /// refuses the call; a call of neither is its person's.
    pub(super) async fn called_from_a_run_of_unknown_input(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Result<bool, SealSessionError> {
        let Some(mut execution) = self.execution_record(execution_id).await? else {
            return Ok(false);
        };
        loop {
            if execution.input.input_chooser_unknown() {
                return Ok(true);
            }
            if execution.input.workflow_execution_id.is_some() {
                break;
            }
            let Some(parent) = execution.hierarchy.parent_execution_id else {
                return Ok(false);
            };
            let Some(found) = self.execution_record(parent).await? else {
                return Ok(true);
            };
            execution = found;
        }
        let run = match (
            execution.input.workflow_execution_id,
            self.workflow_execution_repo.as_ref(),
        ) {
            (Some(run), Some(runs)) => runs
                .find_by_id_for_tenant(
                    &execution.tenant_id,
                    crate::domain::execution::ExecutionId(run),
                )
                .await
                .map_err(|e| {
                    SealSessionError::InternalError(format!("{RUN_RECORD_UNREADABLE}: {e}"))
                })?,
            _ => None,
        };
        Ok(run.is_none_or(|run| {
            run.input_chooser() == crate::domain::workflow::InputChooser::Unknown
        }))
    }

    /// The workload that started the run the call `execution_id` makes is part
    /// of (DEC-117 clause 16): the calling agent's run, or that of one it was
    /// started under. `None` for a call of no such run. A record that cannot
    /// be read refuses the call. Whether the run is a lane's is said by the
    /// mark that `say_started_from` writes.
    pub(super) async fn workload_behind_call(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Result<
        Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
        SealSessionError,
    > {
        let mut next = Some(execution_id);
        while let Some(id) = next {
            let Some(execution) = self.execution_record(id).await? else {
                return Ok(None);
            };
            if let Some(run) = execution.input.workflow_execution_id {
                let run = crate::domain::execution::ExecutionId(run);
                let found = match self.workflow_execution_repo.as_ref() {
                    Some(runs) => runs.find_by_id_for_tenant(&execution.tenant_id, run).await,
                    None => Ok(None),
                };
                let found = found.map_err(|e| {
                    SealSessionError::InternalError(format!("{RUN_RECORD_UNREADABLE}: {e}"))
                })?;
                return Ok(found
                    .and_then(|run| run.workload_initiator)
                    .or(execution.workload_initiator));
            }
            if execution.workload_initiator.is_some() {
                return Ok(execution.workload_initiator);
            }
            next = execution.hierarchy.parent_execution_id;
        }
        Ok(None)
    }

    /// The profile a run's gated step is held to: a workflow run's record's,
    /// else an agent execution's. A record that cannot be read is refused
    /// with the sentence, never read as no profile (aegis-architecture
    /// ITEM-316).
    pub(super) async fn profile_of_run(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Result<Option<uuid::Uuid>, String> {
        if let Some(runs) = self.workflow_execution_repo.as_ref() {
            match runs.find_by_id_for_tenant(tenant_id, execution_id).await {
                Ok(Some(run)) => {
                    return Ok(run
                        .input
                        .get(crate::domain::execution::PROFILE_INPUT_KEY)
                        .and_then(|value| {
                            crate::domain::execution::read_profile_value(value).ok()
                        }))
                }
                Ok(None) => {}
                Err(e) => return Err(format!("{RUN_RECORD_UNREADABLE}: {e}")),
            }
        }
        Ok(self
            .execution_record(execution_id)
            .await
            .map_err(|e| e.to_string())?
            .and_then(|execution| execution.input.profile()))
    }

    /// The workload that started a run (AEGIS ADR-164 W9): a workflow run's
    /// record's, else an agent execution's; none for a run no workload
    /// started. A record that cannot be read is refused with the sentence
    /// (aegis-architecture ITEM-316). Its gated steps follow its manifest
    /// version; under `ask` the workspace's approvers answer them (AEGIS
    /// ADR-164, Update of 2026-12-16, item 3).
    pub(super) async fn workload_of_run(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Result<Option<crate::domain::workload_identity_exchange::WorkloadInitiator>, String> {
        if let Some(runs) = self.workflow_execution_repo.as_ref() {
            match runs.find_by_id_for_tenant(tenant_id, execution_id).await {
                Ok(Some(run)) => return Ok(run.workload_initiator),
                Ok(None) => {}
                Err(e) => return Err(format!("{RUN_RECORD_UNREADABLE}: {e}")),
            }
        }
        Ok(self
            .execution_record(execution_id)
            .await
            .map_err(|e| e.to_string())?
            .and_then(|execution| execution.workload_initiator))
    }

    /// The scopes of the API key that started a run (aa ITEM-417): a
    /// workflow run's record's, else an agent execution's. A run whose record
    /// cannot be read holds none.
    pub(super) async fn key_scopes_of_run(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Option<Vec<String>> {
        if let Some(runs) = self.workflow_execution_repo.as_ref() {
            if let Ok(Some(run)) = runs.find_by_id_for_tenant(tenant_id, execution_id).await {
                return run.key_scopes;
            }
        }
        match self
            .execution_service
            .get_execution_unscoped(execution_id)
            .await
        {
            Ok(execution) => execution.key_scopes,
            Err(_) => Some(Vec::new()),
        }
    }

    pub(super) async fn land_at_gate<F, Fut>(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        person: &str,
        tool: &str,
        arguments: Value,
        land: F,
    ) -> Result<GatedLanding, RepositoryActionError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Value, SealSessionError>>,
    {
        self.land_at_gate_as(
            LANDING_SECURITY_CONTEXT,
            tenant_id,
            execution_id,
            person,
            tool,
            arguments,
            land,
        )
        .await
    }

    /// [`Self::land_at_gate`], its card stored under `stored_under`, by which
    /// the run of the approved call knows whose step it is.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn land_at_gate_as<F, Fut>(
        &self,
        stored_under: &str,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        person: &str,
        tool: &str,
        arguments: Value,
        land: F,
    ) -> Result<GatedLanding, RepositoryActionError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Value, SealSessionError>>,
    {
        use crate::application::tool_approval_service::{GateOutcome, GatedCall};
        use crate::domain::tool_approval::ToolApprovalStatus;

        let workload = self
            .workload_of_run(tenant_id, execution_id)
            .await
            .map_err(RepositoryActionError::Failed)?;
        let key_scopes = self.key_scopes_of_run(tenant_id, execution_id).await;
        let outcome = match &self.tool_approval_service {
            // A gated landing with no approval store has no one to ask: it
            // is refused, never run (security-audits/017).
            None if self.tool_router.requires_approval(tool) => {
                return Err(RepositoryActionError::Failed(
                    crate::application::tool_approval_service::no_approval_store(tool),
                ))
            }
            None => None,
            Some(approvals) if self.tool_router.requires_approval(tool) => Some(
                approvals
                    .gate(GatedCall {
                        key_scopes: key_scopes.as_deref(),
                        workload: workload.as_ref(),
                        tenant_id,
                        user_sub: Some(person).filter(|p| !p.is_empty()),
                        execution_id,
                        agent_id: crate::domain::agent::AgentId(uuid::Uuid::nil()),
                        tool_name: tool,
                        arguments: &arguments,
                        security_context_name: stored_under,
                        conversation_id: None,
                        // The run's profile (AEGIS ADR-140 D9; Updates,
                        // 2026-12-13, D-b revised item 1 (f)).
                        profile_id: self
                            .profile_of_run(tenant_id, execution_id)
                            .await
                            .map_err(RepositoryActionError::Failed)?,
                        contexts: None,
                        contract: self.tool_router.approval_contract(tool),
                        profile_bounds: &[],
                        run_approval: Some(
                            self.held_to_who_stored_it(
                                tenant_id,
                                tool,
                                &arguments,
                                self.run_approval_of_step(tenant_id, execution_id, tool)
                                    .await,
                            )
                            .await,
                        ),
                    })
                    .await
                    .map_err(|e| RepositoryActionError::Failed(e.to_string()))?,
            ),
            Some(_) => None,
        };
        let landed = match outcome {
            // The tool is not gated: the landing runs at once, as an
            // ungated push does.
            None => land().await,
            Some(GateOutcome::Proceed { approval_id }) => {
                let landed = land().await;
                if let Some(approvals) = &self.tool_approval_service {
                    let recorded = landed.clone().map_err(|e| e.to_string());
                    if let Err(e) = approvals.record_outcome(approval_id, &recorded).await {
                        tracing::warn!(approval_id = %approval_id, error = %e, "Failed to record the outcome of an auto-allowed landing");
                    }
                }
                landed
            }
            Some(GateOutcome::Denied { .. }) => {
                return Ok(GatedLanding::NotApproved(landing_not_approved(
                    ToolApprovalStatus::AutoDenied,
                )))
            }
            Some(GateOutcome::Pending { result }) => {
                let mut approval_id = result
                    .get("approval_id")
                    .and_then(Value::as_str)
                    .and_then(|id| {
                        crate::domain::tool_approval::ToolApprovalId::from_string(id).ok()
                    })
                    .ok_or_else(|| {
                        RepositoryActionError::Failed(
                            "the approval gate answered no approval id".to_string(),
                        )
                    })?;
                let approvals = self
                    .tool_approval_service
                    .as_ref()
                    .ok_or(RepositoryActionError::NotConfigured("the approval gate"))?;
                loop {
                    let request = approvals
                        .get_for_user(approval_id, tenant_id, person)
                        .await
                        .map_err(|e| RepositoryActionError::Failed(e.to_string()))?;
                    match request.status {
                        ToolApprovalStatus::Pending => {}
                        ToolApprovalStatus::ApprovedOnce
                        | ToolApprovalStatus::ApprovedAlways
                        | ToolApprovalStatus::AutoAllowed => {
                            if let Some(result) = request.result {
                                // The step goes on waiting, on the card that
                                // was asked in place of this one.
                                match super::provider_applies::asked_in_its_place(tool, &result) {
                                    Some(next) => {
                                        approval_id = next;
                                        continue;
                                    }
                                    None => break Ok(result),
                                }
                            }
                            if let Some(error) = request.error {
                                break Err(RepositoryActionError::Failed(error));
                            }
                        }
                        status => {
                            return Ok(GatedLanding::NotApproved(landing_not_approved(status)))
                        }
                    }
                    tokio::time::sleep(LANDING_POLL).await;
                }
                .map(Ok)?
            }
        };
        landed
            .map(GatedLanding::Landed)
            .map_err(|e| RepositoryActionError::Failed(e.to_string()))
    }

    /// The landing itself, for the workflow execution `execution_id`'s own
    /// step and its person `person` only (AEGIS ADR-141 F8): what
    /// `aegis.git.land` runs once the person approved. Answers the landed
    /// commit, the branch, the ref and the ref's page; a refusal of the git
    /// path answers its sentence under `sentence`, nothing landed. `shown` is
    /// the call as its card showed it (ITEM-370): its `head` lands on its
    /// `into`, or nothing does, and a call that names no `head` is refused.
    pub async fn land_for_interpreter(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        person: &str,
        shown: &Value,
    ) -> Result<Value, SealSessionError> {
        let not_the_workflows =
            || SealSessionError::InvalidArguments(LAND_IS_THE_WORKFLOWS.to_string());
        let repository = match self
            .workflow_run_repository(tenant_id, execution_id.0)
            .await
        {
            Ok(Ok(repository)) => repository,
            Ok(Err(sentence)) => return Ok(json!({ "sentence": sentence })),
            Err(RepositoryActionError::RunNotFound(_)) => return Err(not_the_workflows()),
            Err(e) => return Err(SealSessionError::InternalError(e.to_string())),
        };
        if repository.person.is_empty() || repository.person != person {
            return Err(not_the_workflows());
        }
        let svc = self.git_repo_service.as_ref().ok_or_else(|| {
            SealSessionError::InternalError("git repo service not configured".to_string())
        })?;
        let named = |key: &str| shown.get(key).and_then(Value::as_str);
        let head = named("head");
        if head.is_none() || named("into") != Some(repository.git_ref.as_str()) {
            return Ok(json!({
                "sentence": GitRepoError::ChangedSinceShown.to_string(),
                "branch": repository.branch,
                "ref": repository.git_ref,
            }));
        }
        match svc
            .land_shown(
                repository.run,
                &repository.binding_id,
                tenant_id,
                &repository.person,
                &repository.branch,
                head,
            )
            .await
        {
            Ok(landed) => {
                self.event_bus.publish_execution_event(
                    crate::domain::events::ExecutionEvent::RepositoryLanded {
                        execution_id,
                        label: landed.label.clone(),
                        branch: landed.branch.clone(),
                        git_ref: landed.git_ref.clone(),
                        commit_sha: landed.commit_sha.clone(),
                        branch_url: crate::domain::secrets::RedactedUrl::new(&landed.branch_url),
                        landed_at: chrono::Utc::now(),
                    },
                );
                Ok(json!({
                    "commit_sha": landed.commit_sha,
                    "branch": landed.branch,
                    "ref": landed.git_ref,
                    "branch_url": landed.branch_url,
                }))
            }
            Err(e) => match step_sentence(&e) {
                Some(sentence) => Ok(json!({
                    "sentence": sentence,
                    "branch": repository.branch,
                    "ref": repository.git_ref,
                })),
                None => Err(e.into_refusal()),
            },
        }
    }

    /// `aegis.git.land` (AEGIS ADR-141 F8): answered only for a workflow's
    /// own landing step, which the approval gate runs in the workflow
    /// execution once its person approved; any other caller is refused.
    pub(super) async fn invoke_aegis_git_land(
        &self,
        args: &mut Value,
        caller: Option<&UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> ToolResult {
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        let person = caller.map(|c| c.sub.as_str()).unwrap_or_default();
        self.land_for_interpreter(&tenant_id, execution_id, person, args)
            .await
            .map(ToolInvocationResult::Direct)
    }
}

/// The gate's refusal of a landing its person did not approve: nothing was
/// pushed (AEGIS ADR-141 F8).
fn landing_not_approved(status: crate::domain::tool_approval::ToolApprovalStatus) -> String {
    format!("approval request {}; nothing was landed", status.as_str())
}

/// One volume in the answer of `aegis.volume.list`.
fn listed_volume(listed: &VolumeWithUsage) -> Value {
    let v = &listed.volume;
    json!({
        "id": v.id.to_string(),
        "name": v.name,
        "status": format!("{:?}", v.status),
        "size_limit_bytes": v.size_limit_bytes,
        "created_at": v.created_at,
        "used_bytes": listed.used_bytes,
        "usage_incomplete": listed.usage_incomplete(),
    })
}

/// The answer of `aegis.volume.quota`.
fn quota_answer(reading: &QuotaReading) -> Value {
    let usage = &reading.usage;
    json!({
        "volume_count": usage.volume_count,
        "total_bytes_used": usage.total_bytes_used,
        "max_volumes": usage.tier_limit.max_volumes,
        "total_storage_bytes": usage.tier_limit.total_storage_bytes,
        "max_file_size_bytes": usage.tier_limit.max_file_size_bytes,
        "usage_incomplete": reading.usage_incomplete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::git_repo::{CloneStrategy, GitRef, GitRepoBinding};
    use crate::domain::shared_kernel::{TenantId, VolumeId};

    /// A volume or file tool acts for a person at their plan's limits. A call
    /// for nobody, and one whose identity has no plan, is 403
    /// `CREDENTIAL_BINDING_REQUIRED`, naming the tool.
    #[test]
    fn a_storage_call_acts_for_a_person_with_a_plan() {
        let caller = |identity_kind: IdentityKind| UserIdentity {
            sub: "caller-sub".to_string(),
            realm_slug: "realm".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind,
        };
        let nobody = [
            None,
            Some(caller(IdentityKind::Operator {
                aegis_role: crate::domain::iam::AegisRole::Admin,
            })),
            Some(caller(IdentityKind::ServiceAccount {
                client_id: "a-client".to_string(),
            })),
            Some(caller(IdentityKind::Workload {
                tenant_id: TenantId::consumer(),
                binding: uuid::Uuid::nil(),
                issuer: uuid::Uuid::nil(),
            })),
        ];
        for identity in &nobody {
            let refusal = storage_caller(identity.as_ref(), "aegis.volume.create")
                .expect_err("the call was not refused")
                .refusal();
            assert_eq!(refusal.http_status, 403, "{identity:?}: {refusal:?}");
            assert_eq!(refusal.code, "CREDENTIAL_BINDING_REQUIRED", "{identity:?}");
            assert!(
                refusal.message.starts_with("aegis.volume.create: "),
                "{identity:?}: {refusal:?}"
            );
        }

        let consumer = caller(IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: TenantId::consumer(),
        });
        let member = caller(IdentityKind::TenantUser {
            tenant_slug: "acme".to_string(),
        });
        for (person, tier) in [(consumer, ZaruTier::Pro), (member, ZaruTier::Enterprise)] {
            assert_eq!(
                storage_caller(Some(&person), "aegis.volume.create").expect("a person's call"),
                ("caller-sub".to_string(), tier)
            );
        }
    }

    /// The gate cuts an argument at its limit without a word, so the list
    /// ends before it and says how many it does not name.
    #[test]
    fn a_long_list_of_commits_ends_with_how_many_it_does_not_name() {
        use crate::application::git_clone_executor::{commit_line, CommitsToPush};
        use crate::domain::tool_approval::SUMMARY_ARGUMENT_CHARS;
        let line = commit_line(&"a".repeat(40), &"b".repeat(200), &"c".repeat(200));
        for (count, lines) in [(3, 3), (50, 50), (1_234, 50)] {
            let commits = CommitsToPush {
                branch: "work".to_string(),
                head: "a".repeat(40),
                count,
                newest: vec![line.clone(); lines],
            };
            let shown = commits_shown(&commits, true);
            assert!(shown.chars().count() <= SUMMARY_ARGUMENT_CHARS, "{count}");
            assert!(shown.starts_with(&format!("{count} since the run began\n")));
            let named = shown.matches(&line).count();
            assert!(named >= 3, "{count}: {named} named");
            let end = format!("\nand {} older", count - named);
            assert_eq!(shown.ends_with(&end), named < count, "{count}: {shown}");
        }
    }

    /// `aegis.git.clone`, `aegis.git.list` and `aegis.git.status` answer an
    /// agent with this view of a binding, and the agent's model provider
    /// reads it. It holds the repository's address and nothing of a
    /// credential written into the stored URL: no user info and no secret
    /// query value.
    #[test]
    fn git_tool_answer_holds_the_repository_address_and_no_credential() {
        for (stored, address) in [
            (
                "https://Mk7-git-tool-user:Mk7-git-tool-token@git.example.invalid/o/r.git",
                "git.example.invalid/o/r.git",
            ),
            (
                "https://Mk7-git-tool-token@git.example.invalid/o/r.git?access_token=Mk7-git-tool-query",
                "git.example.invalid/o/r.git",
            ),
            (
                "Mk7-git-tool-user@git.example.invalid:o/r.git",
                "git.example.invalid:o/r.git",
            ),
            (
                "https://git.example.invalid/o/r.git?any=Mk7-git-tool-query",
                "git.example.invalid/o/r.git",
            ),
        ] {
            let binding = GitRepoBinding::new(
                TenantId::consumer(),
                None,
                stored.to_string(),
                GitRef::default(),
                None,
                VolumeId::new(),
                "tool-view".to_string(),
                CloneStrategy::Libgit2,
                false,
                None,
                None,
                None,
            );
            let answer = serde_json::to_string(&redacted_binding(&binding)).unwrap();
            assert!(
                !answer.contains("Mk7-git-tool"),
                "the git tool answer carries a credential from the stored URL: {answer}"
            );
            assert!(
                answer.contains(address),
                "the git tool answer lost the repository's address {address}: {answer}"
            );
        }
    }

    /// A repository that is not used now is answered `CONFLICT` with its
    /// sentence alone, and a workflow's repository step answers it too.
    #[test]
    fn a_repository_not_usable_now_is_answered_conflict_with_the_sentence() {
        let sentence = "This repository cannot be used in this workspace now.";
        assert_eq!(
            step_sentence(&GitRepoError::NotUsableNow).as_deref(),
            Some(sentence)
        );
        match GitRepoError::NotUsableNow.into_refusal() {
            SealSessionError::Answered {
                answer: CallerAnswer::Conflict(message),
                ..
            } => assert_eq!(message, sentence),
            other => panic!("not answered CONFLICT with the sentence: {other:?}"),
        }
    }

    /// What was done although its repository has gone is answered `CONFLICT`
    /// with its sentence alone, and a workflow's repository step answers it
    /// too.
    #[test]
    fn what_was_done_in_a_repository_that_has_gone_is_answered_with_the_sentence() {
        let done = || GitRepoError::DoneThenRemoved("The branch was pushed");
        let sentence =
            "The branch was pushed, but this repository has since been removed from this workspace.";
        assert_eq!(step_sentence(&done()).as_deref(), Some(sentence));
        match done().into_refusal() {
            SealSessionError::Answered {
                answer: CallerAnswer::Conflict(message),
                ..
            } => assert_eq!(message, sentence),
            other => panic!("not answered CONFLICT with the sentence: {other:?}"),
        }
    }

    /// A file that does not exist is named by the caller's own path, to the
    /// agent as to the caller, and another tenant's volume in the same words.
    #[test]
    fn a_missing_file_is_named_by_the_callers_path_alone() {
        let volume = VolumeId::new().0.to_string();
        let missing = || FileOperationsError::NotFound("/aegis/volumes/t/v/notes.md".to_string());
        let told = |e| file_refusal(e, &volume, "/notes.md").to_string();
        let said = told(missing());
        assert!(said.contains("Not found: '/notes.md'"), "{said}");
        assert!(!said.contains("/aegis/volumes"), "{said}");
        assert_eq!(told(FileOperationsError::Unauthorized), said);
        assert_eq!(
            file_refusal(missing(), &volume, "/notes.md")
                .refusal()
                .http_status,
            404
        );
    }

    /// A listed volume says the bytes used, and one whose usage could not be
    /// read says that and no number, as the REST list route does (AEGIS
    /// ADR-079).
    #[test]
    fn a_listed_volume_says_its_used_bytes_or_that_they_could_not_be_read() {
        use crate::domain::volume::{StorageClass, Volume, VolumeBackend, VolumeOwnership};

        let volume = Volume::new(
            "notes".to_string(),
            TenantId::consumer(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: "/aegis/volumes/notes".into(),
            },
            1024,
            VolumeOwnership::persistent("caller-sub"),
        )
        .unwrap();
        for (used_bytes, shown, incomplete) in
            [(Some(512), json!(512), false), (None, Value::Null, true)]
        {
            let answer = listed_volume(&VolumeWithUsage {
                volume: volume.clone(),
                used_bytes,
            });
            assert_eq!(answer["name"], "notes");
            assert_eq!(answer.get("used_bytes"), Some(&shown));
            assert_eq!(answer["usage_incomplete"], incomplete);
        }
    }

    /// A total that leaves out a volume whose usage could not be read says so,
    /// as the REST quota route does (AEGIS ADR-079).
    #[test]
    fn the_quota_answer_says_whether_a_volume_could_not_be_read() {
        use crate::domain::volume::{QuotaUsage, StorageTierLimits};

        let tier_limit = StorageTierLimits::default().limits[&ZaruTier::Free].clone();
        for usage_incomplete in [true, false] {
            let answer = quota_answer(&QuotaReading {
                usage: QuotaUsage {
                    volume_count: 2,
                    total_bytes_used: 512,
                    tier_limit: tier_limit.clone(),
                },
                usage_incomplete,
            });
            assert_eq!(answer["total_bytes_used"], 512);
            assert_eq!(answer["usage_incomplete"], usage_incomplete);
        }
    }

    /// A git binding naming a credential that is not the caller's active
    /// one is answered `INVALID_ARGUMENTS` with the sentence alone (AEGIS
    /// ADR-136 G2a).
    #[test]
    fn a_credential_not_the_callers_is_answered_invalid_arguments_with_the_sentence() {
        match GitRepoError::CredentialNotYours.into_refusal() {
            SealSessionError::Answered {
                answer: CallerAnswer::InvalidArguments(message),
                ..
            } => assert_eq!(
                message,
                "The credential named for this repository is not an active credential of yours."
            ),
            other => panic!(
                "a credential not the caller's was not answered INVALID_ARGUMENTS with the sentence: {other:?}"
            ),
        }
    }

    /// The caller's own credential of another workspace is answered the same
    /// way, with the sentence that says to add it here too, and a workflow's
    /// repository step answers that sentence (AEGIS ADR-136 G2, Update of
    /// 2026-12-30).
    #[test]
    fn a_credential_of_another_workspace_is_answered_with_what_to_do() {
        let sentence = "The credential named for this repository was added in another workspace. Add it in this workspace too to use it here.";
        assert_eq!(
            step_sentence(&GitRepoError::CredentialInAnotherWorkspace).as_deref(),
            Some(sentence)
        );
        match GitRepoError::CredentialInAnotherWorkspace.into_refusal() {
            SealSessionError::Answered {
                answer: CallerAnswer::InvalidArguments(message),
                ..
            } => assert_eq!(message, sentence),
            other => panic!(
                "a credential of another workspace was not answered INVALID_ARGUMENTS with the sentence: {other:?}"
            ),
        }
    }
}

#[cfg(test)]
#[path = "run_git_tools_tests.rs"]
mod run_git_tools_tests;
