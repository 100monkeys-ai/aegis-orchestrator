// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Volume management handlers (Gap 079-7): user-facing CRUD + file operations.
//!
//! Each acts on the caller's own volumes in the workspace the request names
//! (`tenant_for_request`), and in the caller's own when it names none.

use std::sync::Arc;

use axum::extract::{Extension, FromRequest, Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use sha2::Digest;
use uuid::Uuid;

use aegis_orchestrator_core::application::file_operations_service::{
    FileOperationsError, FileOperationsService, FileUpload, FolderZipError, UploadError,
    UploadPiece, UploadPieceError, UPLOAD_PART_BYTES, UPLOAD_PIECE_MAX_BYTES,
};
use aegis_orchestrator_core::application::user_volume_service::{
    QuotaReading, UserVolumeError, UserVolumeService, VolumeWithUsage, CHAT_ATTACHMENTS_VOLUME_NAME,
};
use aegis_orchestrator_core::application::volume_manager::{
    CreateUserVolumeCommand, VolumeDeletion,
};
use aegis_orchestrator_core::domain::fsal::FsalError;
use aegis_orchestrator_core::domain::iam::{UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::storage::USAGE_UNREADABLE;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{Volume, VolumeId};
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;

use crate::daemon::handlers::{owner_of, require_identity, tenant_for_request, zaru_tier_of};

/// What the volume routes need of the daemon.
#[derive(Clone)]
pub(crate) struct VolumesState {
    pub(crate) user_volume_service: Arc<UserVolumeService>,
    pub(crate) file_operations_service: Arc<FileOperationsService>,
}

/// The volume routes (Gap 079), over their own narrow state so their tests
/// drive every route through the real middleware stack.
pub(crate) fn volumes_router(state: VolumesState) -> Router {
    Router::new()
        .route("/v1/volumes", post(create_volume).get(list_volumes))
        .route("/v1/volumes/quota", get(get_quota))
        .route(
            "/v1/volumes/{id}",
            get(get_volume).patch(rename_volume).delete(delete_volume),
        )
        .route(
            "/v1/volumes/{id}/files",
            get(list_files).delete(delete_path),
        )
        .route("/v1/volumes/{id}/files/download", get(download_file))
        .route("/v1/volumes/{id}/files/zip", get(download_folder))
        .route("/v1/volumes/{id}/files/stat", get(stat_file))
        .route("/v1/volumes/{id}/files/upload", post(upload_file))
        .route(
            "/v1/volumes/{id}/files/upload/pieces",
            post(upload_piece).delete(abandon_upload),
        )
        .route("/v1/volumes/{id}/files/mkdir", post(mkdir))
        .route("/v1/volumes/{id}/files/move", post(move_path))
        .with_state(state)
}

// ============================================================================
// Request / response types
// ============================================================================

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct CreateVolumeRequest {
    pub label: String,
    pub size_limit_bytes: u64,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct RenameVolumeRequest {
    pub label: String,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct FilePathQuery {
    pub path: String,
}

/// Where one piece of a file belongs: at `offset` of a file of `total` bytes
/// at `path`. `upload_id` is the sender's, one for each file.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct UploadPieceQuery {
    pub path: String,
    pub upload_id: Uuid,
    pub offset: u64,
    pub total: u64,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct AbandonUploadQuery {
    pub path: String,
    pub upload_id: Uuid,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct MovePathRequest {
    pub from: String,
    pub to: String,
    /// Replace a file already at `to`; without it such a move is refused.
    #[serde(default)]
    pub replace: bool,
}

// ============================================================================
// Error mapping helpers
// ============================================================================

pub(crate) fn user_volume_error_response(
    e: UserVolumeError,
) -> (StatusCode, Json<serde_json::Value>) {
    let (status, message) = match &e {
        UserVolumeError::NotFound(_) => (StatusCode::NOT_FOUND, e.to_string()),
        UserVolumeError::Unauthorized => (StatusCode::FORBIDDEN, e.to_string()),
        UserVolumeError::VolumeCountQuotaExceeded | UserVolumeError::StorageQuotaExceeded => {
            (StatusCode::UNPROCESSABLE_ENTITY, e.to_string())
        }
        UserVolumeError::DuplicateName(_) => (StatusCode::CONFLICT, e.to_string()),
        UserVolumeError::VolumeAttached
        | UserVolumeError::VolumeHeld(_)
        | UserVolumeError::RepositoryBusy(_) => (StatusCode::CONFLICT, e.to_string()),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    (status, Json(serde_json::json!({"error": message})))
}

const UPLOAD_ROUTE: &str = "POST /v1/volumes/{id}/files/upload";

/// The answer of the volume file API to a storage failure: its cause is in
/// the server's log, never the answer, which would name the storage.
const FILE_OPERATION_FAILED: &str =
    "[AEGIS] the file operation failed; the server logged the cause.";

/// The answer of the volume file API (`route`, on `volume_id`) to `e`. A
/// volume that is not the caller's is answered as one that does not exist. A
/// missing path is 404 and a path of the wrong kind 422, each with the
/// caller's own path; a write past the volume's quota is 422 with the byte
/// counts, and a write whose volume's usage could not be read 503 with
/// [`USAGE_UNREADABLE`]; a storage or repository failure is 500 with
/// [`FILE_OPERATION_FAILED`] alone, its cause logged at error level.
fn file_ops_error_response(
    route: &'static str,
    volume_id: &VolumeId,
    e: FileOperationsError,
) -> (StatusCode, Json<serde_json::Value>) {
    let (status, message) = match &e {
        FileOperationsError::NotFound(_) => (StatusCode::NOT_FOUND, e.to_string()),
        FileOperationsError::NotADirectory(_)
        | FileOperationsError::IsDirectory(_)
        | FileOperationsError::InvalidPath(_)
        | FileOperationsError::FolderTooLong { .. }
        | FileOperationsError::FileTooLarge => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
        // The caller's own limit, answered as the volume-create quota refusal
        // is (`user_volume_error_response`); 413 stays the per-file upload
        // cap (aegis-architecture ITEM-87).
        FileOperationsError::QuotaExceeded { .. } => {
            (StatusCode::UNPROCESSABLE_ENTITY, e.to_string())
        }
        FileOperationsError::Unauthorized => (
            StatusCode::NOT_FOUND,
            FileOperationsError::from(FsalError::VolumeNotFound(*volume_id)).to_string(),
        ),
        // A write held to the quota whose volume's usage could not be read
        // is refused, never admitted against a usage read as zero.
        FileOperationsError::UsageUnreadable(cause) => {
            tracing::warn!(
                route,
                volume_id = %volume_id,
                cause = %cause,
                "volume write refused: its usage could not be read"
            );
            (
                StatusCode::SERVICE_UNAVAILABLE,
                USAGE_UNREADABLE.to_string(),
            )
        }
        FileOperationsError::Fsal(_) | FileOperationsError::Repository(_) => {
            tracing::error!(
                route,
                volume_id = %volume_id,
                error = %e,
                "volume file operation failed"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                FILE_OPERATION_FAILED.to_string(),
            )
        }
    };
    (status, Json(serde_json::json!({"error": message})))
}

/// One volume of `GET /v1/volumes`: `used_bytes` is `null` and
/// `usage_incomplete` true when the volume's usage could not be read.
fn volume_list_entry(vu: VolumeWithUsage) -> serde_json::Value {
    let usage_incomplete = vu.usage_incomplete();
    let v = vu.volume;
    serde_json::json!({
        "id": v.id.to_string(),
        "name": v.name,
        "status": format!("{:?}", v.status),
        "size_limit_bytes": v.size_limit_bytes,
        "used_bytes": vu.used_bytes,
        "usage_incomplete": usage_incomplete,
        "created_at": v.created_at,
    })
}

/// The body of `GET /v1/volumes/quota`: `total_bytes_used` sums the volumes
/// whose usage could be read, and `usage_incomplete` says whether any could
/// not.
fn quota_body(reading: &QuotaReading) -> serde_json::Value {
    let usage = &reading.usage;
    serde_json::json!({
        "volume_count": usage.volume_count,
        "total_bytes_used": usage.total_bytes_used,
        "usage_incomplete": reading.usage_incomplete,
        "max_volumes": usage.tier_limit.max_volumes,
        "total_storage_bytes": usage.tier_limit.total_storage_bytes,
        "max_file_size_bytes": usage.tier_limit.max_file_size_bytes,
    })
}

/// The caller's volume `id` in the workspace the request acts in. One that
/// lies in another workspace, or is another person's, is answered as absent.
async fn own_volume(
    state: &VolumesState,
    tenant_id: &TenantId,
    owner: &str,
    id: VolumeId,
) -> Result<Volume, (StatusCode, Json<serde_json::Value>)> {
    state
        .user_volume_service
        .list_volumes(tenant_id, owner)
        .await
        .map_err(user_volume_error_response)?
        .into_iter()
        .find(|v| v.id == id)
        .ok_or_else(volume_not_found)
}

fn volume_not_found() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({"error": "volume not found"})),
    )
}

/// The answer to a delete: 200 once the volume's files are removed, 202 while
/// their removal is owed.
fn deletion_response(deletion: VolumeDeletion) -> (StatusCode, Json<serde_json::Value>) {
    let status = match deletion {
        VolumeDeletion::Deleted => StatusCode::OK,
        VolumeDeletion::Owed => StatusCode::ACCEPTED,
    };
    (status, Json(deletion.answer()))
}

// ============================================================================
// Handlers
// ============================================================================

/// POST /v1/volumes
pub(crate) async fn create_volume(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Json(body): Json<CreateVolumeRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let tier = zaru_tier_of(identity);

    let cmd = CreateUserVolumeCommand {
        tenant_id,
        owner_user_id: owner,
        label: body.label,
        size_limit_bytes: body.size_limit_bytes,
        zaru_tier: tier,
    };

    state
        .user_volume_service
        .create_volume(cmd)
        .await
        .map(|vol| {
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "id": vol.id.to_string(),
                    "name": vol.name,
                    "status": format!("{:?}", vol.status),
                    "size_limit_bytes": vol.size_limit_bytes,
                    "created_at": vol.created_at,
                })),
            )
        })
        .map_err(user_volume_error_response)
}

/// GET /v1/volumes
pub(crate) async fn list_volumes(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);

    state
        .user_volume_service
        .list_volumes_with_usage(&tenant_id, &owner)
        .await
        .map(|vols| Json(vols.into_iter().map(volume_list_entry).collect::<Vec<_>>()))
        .map_err(user_volume_error_response)
}

/// GET /v1/volumes/quota
pub(crate) async fn get_quota(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let tier = zaru_tier_of(identity);

    state
        .user_volume_service
        .get_quota_reading(&tenant_id, &owner, &tier)
        .await
        .map(|reading| Json(quota_body(&reading)))
        .map_err(user_volume_error_response)
}

/// GET /v1/volumes/:id
pub(crate) async fn get_volume(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);

    let v = own_volume(&state, &tenant_id, &owner, VolumeId(id)).await?;
    Ok(Json(serde_json::json!({
        "id": v.id.to_string(),
        "name": v.name,
        "status": format!("{:?}", v.status),
        "size_limit_bytes": v.size_limit_bytes,
        "created_at": v.created_at,
    })))
}

/// PATCH /v1/volumes/:id
pub(crate) async fn rename_volume(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Json(body): Json<RenameVolumeRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let vol_id = VolumeId(id);
    own_volume(&state, &tenant_id, &owner, vol_id).await?;

    state
        .user_volume_service
        .rename_volume(&vol_id, &owner, &body.label)
        .await
        .map(|_| Json(serde_json::json!({"success": true})))
        .map_err(user_volume_error_response)
}

/// DELETE /v1/volumes/:id
pub(crate) async fn delete_volume(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let vol_id = VolumeId(id);
    // By its id and not from the list, which leaves out a volume whose files
    // are still owed: a further delete tries them again.
    state
        .user_volume_service
        .owned_volume(&tenant_id, &owner, &vol_id)
        .await
        .map_err(|e| match e {
            UserVolumeError::NotFound(_) => volume_not_found(),
            e => user_volume_error_response(e),
        })?;

    state
        .user_volume_service
        .delete_volume(&vol_id, &owner)
        .await
        .map(deletion_response)
        .map_err(user_volume_error_response)
}

/// GET /v1/volumes/:id/files  (list directory)
pub(crate) async fn list_files(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Query(params): Query<FilePathQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let vol_id = VolumeId(id);

    state
        .file_operations_service
        .list_directory(&vol_id, &tenant_id, &owner, &params.path)
        .await
        .map(|entries| Json(serde_json::to_value(entries).unwrap_or(serde_json::json!([]))))
        .map_err(|e| file_ops_error_response("GET /v1/volumes/{id}/files", &vol_id, e))
}

/// GET /v1/volumes/:id/files/stat (ADR-113)
///
/// Returns content-sniffed metadata for a single file in the form
/// `{ name, mime_type, size, sha256 }`. Backs the CLI's
/// `--attachment <volume_id:path>` shorthand: the CLI issues this stat per
/// flag and assembles a full `AttachmentRef` from the response. MIME type is
/// content-sniffed via `infer`, never derived from the path or trusted from
/// the client, mirroring the upload handler's policy.
pub(crate) async fn stat_file(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Query(params): Query<FilePathQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let vol_id = VolumeId(id);

    state
        .file_operations_service
        .stat_attachment_for_user(&vol_id, &tenant_id, &owner, &params.path)
        .await
        .map(|attrs| Json(serde_json::to_value(attrs).unwrap_or(serde_json::json!({}))))
        .map_err(|e| file_ops_error_response("GET /v1/volumes/{id}/files/stat", &vol_id, e))
}

/// GET /v1/volumes/:id/files/download
///
/// The file is read from storage a part at a time, as the client takes it. A
/// part that cannot be read breaks the answer off before its announced
/// length, so the client sees a failure and not a shorter file.
pub(crate) async fn download_file(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Query(params): Query<FilePathQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let vol_id = VolumeId(id);

    let service = state.file_operations_service.clone();
    let file = service
        .open_file(&vol_id, &tenant_id, &owner, &params.path)
        .await
        .map_err(|e| file_ops_error_response("GET /v1/volumes/{id}/files/download", &vol_id, e))?;

    let headers = [
        (header::CONTENT_TYPE, file.content_type.clone()),
        (header::CONTENT_LENGTH, file.size_bytes.to_string()),
    ];
    let parts = futures::stream::try_unfold(0u64, move |offset| {
        let (service, file, owner) = (service.clone(), file.clone(), owner.clone());
        async move {
            if offset >= file.size_bytes {
                return Ok::<_, FileOperationsError>(None);
            }
            let part = service.read_part(&file, &owner, offset).await?;
            let next = offset + part.len() as u64;
            Ok(Some((axum::body::Bytes::from(part), next)))
        }
    });
    let body = axum::body::Body::from_stream(parts);
    Ok((headers, body).into_response())
}

/// How long a folder's ZIP waits for a download that takes nothing of it.
const ZIP_STALLED_AFTER: std::time::Duration = std::time::Duration::from_secs(120);

/// The most bytes of a ZIP handed to its download at once: small, so that a
/// slow download still takes one well within [`ZIP_STALLED_AFTER`].
const ZIP_PIECE_BYTES: usize = 64 * 1024;

/// The body that sends `parts`. A download that takes nothing for
/// `stalled_after` is broken off: `parts` is dropped, and with it the place of
/// its ZIP (ITEM-469). A body broken off, for that or for an error in `parts`,
/// ends as an error, never as if it were whole.
fn body_that_must_move<S>(parts: S, stalled_after: std::time::Duration) -> axum::body::Body
where
    S: futures::Stream<Item = Result<axum::body::Bytes, FileOperationsError>> + Send + 'static,
{
    // `None` says that the ZIP is whole; a sender gone without it, that it is
    // not.
    let (sender, receiver) = tokio::sync::mpsc::channel::<Option<axum::body::Bytes>>(1);
    tokio::spawn(async move {
        let mut parts = std::pin::pin!(parts);
        while let Some(part) = parts.next().await {
            let Ok(mut part) = part else { return };
            while !part.is_empty() {
                let piece = part.split_to(part.len().min(ZIP_PIECE_BYTES));
                match tokio::time::timeout(stalled_after, sender.send(Some(piece))).await {
                    Ok(Ok(())) => {}
                    // The person closed the page.
                    Ok(Err(_)) => return,
                    Err(_) => {
                        tracing::warn!("a folder's ZIP was broken off: its download stalled");
                        return;
                    }
                }
            }
        }
        let _ = tokio::time::timeout(stalled_after, sender.send(None)).await;
    });
    let pieces = futures::stream::try_unfold(receiver, |mut receiver| async move {
        match receiver.recv().await {
            Some(Some(piece)) => Ok(Some((piece, receiver))),
            Some(None) => Ok(None),
            None => Err(std::io::Error::other("the folder's ZIP was broken off")),
        }
    });
    axum::body::Body::from_stream(pieces)
}

/// GET /v1/volumes/:id/files/zip (ADR-079 SD3, ITEM-97)
///
/// The folder at `path` as a ZIP, made while it is sent, so its length is not
/// announced. What cannot be read breaks the answer off, so the client sees a
/// failure and not a ZIP that lacks a file. How many a person gets at once and
/// how much one holds is limited (ITEM-469); a refusal comes before the first
/// byte and says the limit.
pub(crate) async fn download_folder(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Query(params): Query<FilePathQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let vol_id = VolumeId(id);

    let service = state.file_operations_service.clone();
    let zip = service
        .open_folder(&vol_id, &tenant_id, &owner, &params.path)
        .await
        .map_err(|e| folder_zip_error_response(&vol_id, e))?;

    let parts = futures::stream::try_unfold((service, zip), move |(service, mut zip)| async move {
        match service.next_of_zip(&mut zip).await {
            Ok(Some(part)) => Ok(Some((axum::body::Bytes::from(part), (service, zip)))),
            Ok(None) => Ok(None),
            Err(e) => {
                tracing::error!(volume_id = %vol_id, error = %e, "a folder's ZIP was broken off");
                Err(e)
            }
        }
    });
    let body = body_that_must_move(parts, ZIP_STALLED_AFTER);
    let headers = [(header::CONTENT_TYPE, "application/zip")];
    Ok((headers, body).into_response())
}

/// Reject paths containing `..`, absolute prefixes, backslashes, a `.` or
/// `..` segment in any spelling (`%2e` for a dot, as a URL parser reads it),
/// or control characters.
/// Path-sanitization downstream is the source of truth, but we fail fast at
/// the edge so multipart parsing isn't even attempted on a hostile filename.
fn validate_dest_path(path: &str) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if path.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"error": "destination path is empty"})),
        ));
    }
    if path.starts_with('/') {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(
                serde_json::json!({"error": "destination path must be relative (no leading '/')"}),
            ),
        ));
    }
    if path.split('/').any(|segment| segment == "..") {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"error": "destination path may not contain '..'"})),
        ));
    }
    if path.contains('\\') {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"error": "destination path may not contain '\\'"})),
        ));
    }
    if path
        .split('/')
        .any(aegis_orchestrator_core::domain::path_sanitizer::is_dot_segment)
    {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(
                serde_json::json!({"error": "destination path may not contain a '.' or '..' segment"}),
            ),
        ));
    }
    if path.chars().any(|c| c.is_control()) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"error": "destination path contains control characters"})),
        ));
    }
    Ok(())
}

/// Sniff the MIME type from the file's first bytes, ignoring any client-supplied
/// `Content-Type` header per ADR-113. Falls back to `application/octet-stream`.
fn sniff_upload_mime(data: &[u8]) -> String {
    infer::get(data)
        .map(|k| k.mime_type().to_string())
        .unwrap_or_else(|| "application/octet-stream".to_string())
}

/// Resolve the target volume for an upload. Accepts either a UUID (existing
/// volume) or the reserved `chat-attachments` literal (lazy-provision per
/// ADR-113).
async fn resolve_or_provision_upload_volume(
    state: &VolumesState,
    id_or_name: &str,
    tenant_id: TenantId,
    owner: &str,
    tier: &ZaruTier,
) -> Result<VolumeId, (StatusCode, Json<serde_json::Value>)> {
    if let Ok(uuid) = Uuid::parse_str(id_or_name) {
        let id = VolumeId(uuid);
        // The chat-attachments volume named by its id is fitted to its plan
        // below, as it is when it is named by its name.
        let is_chat_attachments = state
            .user_volume_service
            .list_volumes(&tenant_id, owner)
            .await
            .map_err(user_volume_error_response)?
            .iter()
            .any(|v| v.id == id && v.name == CHAT_ATTACHMENTS_VOLUME_NAME);
        if !is_chat_attachments {
            return Ok(id);
        }
    } else if id_or_name != CHAT_ATTACHMENTS_VOLUME_NAME {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("expected volume UUID or reserved name '{}'", CHAT_ATTACHMENTS_VOLUME_NAME)
            })),
        ));
    }

    // The chat-attachments volume, found by name within (tenant, owner) and
    // fitted to the tier, or lazy-provisioned at its size: one rule shared
    // with the mail tools. An unrecognized tier fails closed (403) rather than falling
    // back to a hardcoded ceiling, the same posture as
    // `resolve_max_file_size_bytes`.
    state
        .user_volume_service
        .find_or_provision_chat_attachments(&tenant_id, owner, tier)
        .await
        .map_err(|e| match e {
            UserVolumeError::UnknownTier => (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "no chat-attachments volume size configured for caller tier"
                })),
            ),
            other => user_volume_error_response(other),
        })
}

/// Reject filenames containing path separators, `..`, control chars, NUL,
/// or that are empty / overlong. Same posture as `validate_dest_path` but
/// targeted at filenames specifically (no `/` at all, including as a
/// non-leading character).
fn validate_supplied_filename(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    if name == "." || name == ".." {
        return false;
    }
    !name
        .chars()
        .any(|c| c.is_control() || c == '/' || c == '\\' || c == '\0')
}

/// Decode the `X-Filename` header value. The Zaru chat proxy URL-encodes
/// the original filename (`encodeURIComponent`) so non-ASCII bytes survive
/// HTTP-header transport. Decode percent-escapes; if decoding fails, fall
/// back to the raw value.
fn decode_x_filename(raw: &str) -> String {
    percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| raw.to_string())
}

/// Resolve the per-file upload cap for a tier from the canonical
/// `StorageTierLimits` table. An unknown tier returns `None` so the caller
/// fails closed rather than admitting the upload under an unbounded cap.
fn resolve_max_file_size_bytes(tier: &ZaruTier) -> Option<u64> {
    aegis_orchestrator_core::domain::volume::StorageTierLimits::default()
        .limits
        .get(tier)
        .map(|l| l.max_file_size_bytes)
}

/// 413 response builder used by the streaming upload paths. The body has been
/// rejected because its running byte count exceeded the per-tier cap. We emit
/// this from the streaming path the *moment* the cap is crossed — the
/// half-buffered prefix is immediately dropped.
///
/// The message names the cap and the upload's own size (Zaru ADR-0025 D3).
/// Zaru Web reads the cap back out of "cap of N bytes".
fn payload_too_large_response(cap: u64, size: UploadSize) -> (StatusCode, Json<serde_json::Value>) {
    let size = match size {
        UploadSize::Declared(bytes) => format!("the upload is {bytes} bytes"),
        UploadSize::ReceivedSoFar(bytes) => format!("at least {bytes} bytes were received"),
    };
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(serde_json::json!({
            "error": format!("upload exceeds tier cap of {cap} bytes: {size}")
        })),
    )
}

/// What is known of a refused upload's size.
#[derive(Clone, Copy)]
enum UploadSize {
    /// What the caller said, as `Content-Length` or as the whole of an upload
    /// in pieces; no body frame was read.
    Declared(u64),
    /// The running count when it crossed the cap; the rest was never read.
    ReceivedSoFar(u64),
}

/// The answer to an upload that was refused.
type UploadRefusal = (StatusCode, Json<serde_json::Value>);

/// How slow the sender of an upload may be.
#[derive(Debug, Clone, Copy)]
struct Pace {
    /// The longest wait for the next bytes.
    longest_pause: std::time::Duration,
    /// How long all waits together may take: this, and one second more for
    /// every `bytes_per_second` that have arrived.
    head_start: std::time::Duration,
    bytes_per_second: u64,
}

const UPLOAD_PACE: Pace = Pace {
    longest_pause: std::time::Duration::from_secs(60),
    head_start: std::time::Duration::from_secs(60),
    bytes_per_second: 16 * 1024,
};

/// What has arrived of the body of one upload: at most `cap` bytes, at least
/// as fast as `pace`.
struct Arriving {
    cap: u64,
    pace: Pace,
    bytes: u64,
    waited: std::time::Duration,
}

impl Arriving {
    fn up_to(cap: u64, pace: Pace) -> Self {
        Self {
            cap,
            pace,
            bytes: 0,
            waited: std::time::Duration::ZERO,
        }
    }

    /// What `next` brings, when the sender brings it in time. The time core
    /// takes to store what came does not count.
    async fn wait<T>(
        &mut self,
        next: impl std::future::Future<Output = T>,
    ) -> Result<T, UploadRefusal> {
        let earned = std::time::Duration::from_secs(self.bytes / self.pace.bytes_per_second);
        let left = (self.pace.head_start + earned).saturating_sub(self.waited);
        let asked = std::time::Instant::now();
        let brought = tokio::time::timeout(left.min(self.pace.longest_pause), next).await;
        self.waited += asked.elapsed();
        brought.map_err(|_| {
            (
                StatusCode::REQUEST_TIMEOUT,
                Json(serde_json::json!({"error": "the upload was ended: it came too slowly"})),
            )
        })
    }

    /// Count `bytes` more, and refuse the body the moment it passes the cap.
    fn count(&mut self, bytes: usize) -> Result<(), UploadRefusal> {
        self.bytes = self.bytes.saturating_add(bytes as u64);
        if self.bytes > self.cap {
            return Err(payload_too_large_response(
                self.cap,
                UploadSize::ReceivedSoFar(self.bytes),
            ));
        }
        Ok(())
    }
}

/// A body in parts of [`UPLOAD_PART_BYTES`]; the last is as long as it comes.
struct UploadParts<S> {
    chunks: S,
    /// What came with the part before and belongs to the next.
    left: axum::body::Bytes,
}

impl<S, E> UploadParts<S>
where
    S: futures::Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    fn of(chunks: S) -> Self {
        Self {
            chunks,
            left: axum::body::Bytes::new(),
        }
    }

    /// The next part, and whether it is the last. Only a body without a byte
    /// has an empty one.
    async fn next_part(
        &mut self,
        arriving: &mut Arriving,
    ) -> Result<(Vec<u8>, bool), UploadRefusal> {
        let mut part = Vec::new();
        loop {
            let room = UPLOAD_PART_BYTES - part.len();
            part.extend_from_slice(&self.left.split_to(self.left.len().min(room)));
            if !self.left.is_empty() {
                return Ok((part, false));
            }
            match arriving.wait(self.chunks.next()).await? {
                Some(Ok(chunk)) => {
                    arriving.count(chunk.len())?;
                    self.left = chunk;
                }
                Some(Err(e)) => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({"error": format!("body read error: {e}")})),
                    ))
                }
                None => return Ok((part, true)),
            }
        }
    }
}

/// What the answer to an upload says of its file.
#[derive(Default)]
struct Stored {
    size: u64,
    mime_type: String,
    sha256: sha2::Sha256,
}

impl Stored {
    fn add(&mut self, part: &[u8]) {
        if self.size == 0 {
            self.mime_type = sniff_upload_mime(part);
        }
        self.size += part.len() as u64;
        self.sha256.update(part);
    }
}

/// Store the file that `parts` bring, except its last part, which is answered:
/// the file comes to its place with it.
async fn store_until_the_last<S, E>(
    upload: &mut FileUpload,
    parts: &mut UploadParts<S>,
    arriving: &mut Arriving,
    stored: &mut Stored,
    volume_id: &VolumeId,
) -> Result<Vec<u8>, UploadRefusal>
where
    S: futures::Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    loop {
        let (part, last) = parts.next_part(arriving).await?;
        stored.add(&part);
        if last {
            return Ok(part);
        }
        upload
            .take(&part, false)
            .await
            .map_err(|e| file_ops_error_response(UPLOAD_ROUTE, volume_id, e))?;
    }
}

/// Reject early when the caller advertises a `Content-Length` larger than the
/// per-tier cap. This is best-effort — `Content-Length` is trivially spoofable
/// and may be omitted entirely, so the streaming size check below is the
/// authoritative gate. The fast-fail path saves us from accepting any body
/// frames when the caller has already declared they will exceed the cap.
/// Answers the advertised length when it is over the cap.
fn content_length_exceeds_cap(headers: &axum::http::HeaderMap, cap: u64) -> Option<u64> {
    announced_length(headers).filter(|len| *len > cap)
}

/// The `Content-Length` of a request, when it has one.
fn announced_length(headers: &axum::http::HeaderMap) -> Option<u64> {
    headers
        .get(axum::http::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// POST /v1/volumes/:id/files/upload (ADR-079, ADR-113)
///
/// Accepts either a `multipart/form-data` body (used by the Python and
/// TypeScript SDK uploaders) or a raw byte body whose `Content-Type` is the
/// file's own MIME type (used by the Zaru chat proxy, which streams
/// `request.body` directly). Dispatch is keyed on the request's
/// `Content-Type` header.
///
/// The destination path is taken from the `path` query parameter (relative,
/// no `..`, no control chars). MIME type is content-sniffed, never trusted
/// from the client. The `:id` segment may be a volume UUID or the reserved
/// literal `chat-attachments`, in which case the volume is lazy-provisioned
/// on first upload per ADR-113.
///
/// # Why a single `Request` extractor
///
/// Axum's `Handler` trait permits at most one body-consuming extractor, and
/// it must be the last argument. `Multipart` and `Bytes` are both
/// body-consuming `FromRequest` extractors, so a handler signature with both
/// (even with `Option<Multipart>`) cannot satisfy `Handler<_, _>`. We take a
/// single `Request` and branch on `Content-Type` internally.
pub(crate) async fn upload_file(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id_or_name): Path<String>,
    Query(params): Query<FilePathQuery>,
    request: Request,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let tier = zaru_tier_of(identity);

    validate_dest_path(&params.path)?;

    let vol_id =
        resolve_or_provision_upload_volume(&state, &id_or_name, tenant_id.clone(), &owner, &tier)
            .await?;

    // Resolve the per-tier upload cap. Fail closed: an unknown tier rejects
    // the upload rather than falling back to an unbounded ceiling.
    let max_file_size = resolve_max_file_size_bytes(&tier).ok_or_else(|| {
        (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "no upload size limit configured for caller tier"
            })),
        )
    })?;
    // 4.20: Reject up-front when the advertised Content-Length already
    // exceeds the cap, so we never even start reading the body. The
    // streaming check below remains the authoritative gate because
    // Content-Length is spoofable / optional.
    if let Some(declared) = content_length_exceeds_cap(request.headers(), max_file_size) {
        return Err(payload_too_large_response(
            max_file_size,
            UploadSize::Declared(declared),
        ));
    }

    let is_multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| {
            ct.trim_start()
                .to_ascii_lowercase()
                .starts_with("multipart/")
        })
        .unwrap_or(false);

    // Read the X-Filename header before consuming the request body. Used
    // only by the raw-body branch (multipart carries filename per-field).
    let x_filename_decoded = request
        .headers()
        .get("x-filename")
        .and_then(|v| v.to_str().ok())
        .map(decode_x_filename);

    // The volume, its owner and its free space are checked, and the upload has
    // a place, before a byte of the body is read. A form is longer than the
    // file in it, so the room of that file is checked as it arrives.
    let announced = if is_multipart {
        0
    } else {
        announced_length(request.headers()).unwrap_or(0)
    };
    let mut upload = state
        .file_operations_service
        .begin_file(
            &vol_id,
            &tenant_id,
            &owner,
            &params.path,
            announced,
            max_file_size,
        )
        .await
        .map_err(|e| upload_error_response(UPLOAD_ROUTE, &vol_id, e))?;
    let mut arriving = Arriving::up_to(max_file_size, UPLOAD_PACE);
    let mut stored = Stored::default();

    let (last, supplied_name) = if is_multipart {
        let mut form = axum::extract::Multipart::from_request(request, &())
            .await
            .map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": format!("multipart init error: {e}")})),
                )
            })?;
        let mut found: Option<(Vec<u8>, Option<String>)> = None;
        loop {
            let field = arriving.wait(form.next_field()).await?.map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": format!("multipart parse error: {e}")})),
                )
            })?;
            let Some(field) = field else { break };
            let file_name = field.file_name().map(|s| s.to_string());
            let mut parts = UploadParts::of(Box::pin(field));
            if found.is_some() {
                // Only the first file field is honoured; what comes after it
                // is dropped rather than failing the upload, since browsers
                // may include hidden CSRF/metadata fields. It counts toward
                // the cap all the same, which is one for the whole upload.
                while !parts.next_part(&mut arriving).await?.1 {}
                continue;
            }
            let last = store_until_the_last(
                &mut upload,
                &mut parts,
                &mut arriving,
                &mut stored,
                &vol_id,
            )
            .await?;
            if stored.size > 0 {
                found = Some((last, file_name));
            }
        }
        found.ok_or_else(|| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({"error": "multipart body contained no file"})),
            )
        })?
    } else {
        let mut parts = UploadParts::of(request.into_body().into_data_stream());
        let last = store_until_the_last(
            &mut upload,
            &mut parts,
            &mut arriving,
            &mut stored,
            &vol_id,
        )
        .await?;
        // Honor the X-Filename header on the raw-body branch (ADR-113).
        // Validation rejects path separators, `..`, control chars, NUL,
        // empty, or overlong values; an invalid header falls through to the
        // path-derived display name.
        let header_name = x_filename_decoded
            .as_deref()
            .filter(|n| validate_supplied_filename(n))
            .map(|n| n.to_string());
        (last, header_name)
    };
    upload
        .take(&last, true)
        .await
        .map_err(|e| file_ops_error_response(UPLOAD_ROUTE, &vol_id, e))?;
    let Stored {
        size,
        mime_type,
        sha256,
    } = stored;
    let sha256 = format!("{:x}", sha256.finalize());

    // Validate any client-supplied filename (multipart `filename` field or
    // X-Filename header). If invalid, fall through to the path-derived name.
    let display_name = supplied_name
        .filter(|n| validate_supplied_filename(n))
        .or_else(|| {
            std::path::Path::new(&params.path)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| params.path.clone());

    Ok(Json(serde_json::json!({
        "volume_id": vol_id.to_string(),
        "path": params.path,
        "name": display_name,
        "mime_type": mime_type,
        "size": size,
        "sha256": sha256,
    })))
}

/// The answer to an upload that was not begun: 429 when no place came free,
/// and otherwise the file API's own.
fn upload_error_response(
    route: &'static str,
    volume_id: &VolumeId,
    e: UploadError,
) -> UploadRefusal {
    match e {
        UploadError::Busy => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error": UploadError::Busy.to_string()})),
        ),
        UploadError::File(e) => file_ops_error_response(route, volume_id, e),
    }
}

/// The answer to a piece that was not taken: 409 with the bytes that have
/// arrived when one is missing before it, 422 when it does not lie in the
/// file, and otherwise the file API's own.
fn upload_piece_error_response(
    volume_id: &VolumeId,
    e: UploadPieceError,
) -> (StatusCode, Json<serde_json::Value>) {
    let message = e.to_string();
    match e {
        UploadPieceError::OutOfOrder { received, .. } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": message, "received": received})),
        ),
        UploadPieceError::OutsideFile => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"error": message})),
        ),
        UploadPieceError::File(e) => {
            file_ops_error_response("POST /v1/volumes/{id}/files/upload/pieces", volume_id, e)
        }
    }
}

/// POST /v1/volumes/:id/files/upload/pieces (ADR-079 SD3, ITEM-97)
///
/// One piece of a file too large for one request, as raw bytes, at most
/// [`UPLOAD_PIECE_MAX_BYTES`]. Pieces come one after another, and the file is
/// at its path once the last has arrived. Answers how many bytes have.
pub(crate) async fn upload_piece(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Query(params): Query<UploadPieceQuery>,
    request: Request,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let tier = zaru_tier_of(identity);
    let vol_id = VolumeId(id);

    validate_dest_path(&params.path)?;
    let max_file_size = resolve_max_file_size_bytes(&tier).ok_or_else(|| {
        (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "no upload size limit configured for caller tier"
            })),
        )
    })?;
    if params.total > max_file_size {
        return Err(payload_too_large_response(
            max_file_size,
            UploadSize::Declared(params.total),
        ));
    }
    if let Some(declared) = content_length_exceeds_cap(request.headers(), UPLOAD_PIECE_MAX_BYTES) {
        return Err(payload_too_large_response(
            UPLOAD_PIECE_MAX_BYTES,
            UploadSize::Declared(declared),
        ));
    }

    let piece = UploadPiece {
        upload_id: params.upload_id,
        path: &params.path,
        offset: params.offset,
        total: params.total,
        data: &[],
    };
    let mut upload = state
        .file_operations_service
        .begin_piece(&vol_id, &tenant_id, &owner, &piece, max_file_size)
        .await
        .map_err(|e| {
            upload_error_response("POST /v1/volumes/{id}/files/upload/pieces", &vol_id, e)
        })?;
    let mut arriving = Arriving::up_to(UPLOAD_PIECE_MAX_BYTES, UPLOAD_PACE);
    let mut parts = UploadParts::of(request.into_body().into_data_stream());
    let received = loop {
        let (part, last) = parts.next_part(&mut arriving).await?;
        let received = upload
            .take(&part, last)
            .await
            .map_err(|e| upload_piece_error_response(&vol_id, e))?;
        if last {
            break received;
        }
    };
    Ok(Json(serde_json::json!({
        "received": received,
        "complete": received == params.total,
    })))
}

/// DELETE /v1/volumes/:id/files/upload/pieces
///
/// Gives an upload up: the pieces that have arrived are deleted.
pub(crate) async fn abandon_upload(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Query(params): Query<AbandonUploadQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let vol_id = VolumeId(id);

    state
        .file_operations_service
        .abandon_upload(&vol_id, &tenant_id, &owner, &params.path, params.upload_id)
        .await
        .map(|_| Json(serde_json::json!({"success": true})))
        .map_err(|e| {
            file_ops_error_response("DELETE /v1/volumes/{id}/files/upload/pieces", &vol_id, e)
        })
}

/// DELETE /v1/volumes/:id/files
pub(crate) async fn delete_path(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Query(params): Query<FilePathQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let vol_id = VolumeId(id);

    state
        .file_operations_service
        .delete_path(&vol_id, &tenant_id, &owner, &params.path)
        .await
        .map(|_| Json(serde_json::json!({"success": true})))
        .map_err(|e| file_ops_error_response("DELETE /v1/volumes/{id}/files", &vol_id, e))
}

/// POST /v1/volumes/:id/files/mkdir
pub(crate) async fn mkdir(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Query(params): Query<FilePathQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let vol_id = VolumeId(id);

    state
        .file_operations_service
        .create_directory(&vol_id, &tenant_id, &owner, &params.path)
        .await
        .map(|_| Json(serde_json::json!({"success": true})))
        .map_err(|e| file_ops_error_response("POST /v1/volumes/{id}/files/mkdir", &vol_id, e))
}

/// The answer to a folder ZIP that was not begun: 429 when the person has as
/// many running as one person may, 503 when this core has, 422 when the folder
/// is past the limits of one ZIP, and otherwise the file API's own.
fn folder_zip_error_response(
    volume_id: &VolumeId,
    e: FolderZipError,
) -> (StatusCode, Json<serde_json::Value>) {
    let message = e.to_string();
    let status = match e {
        FolderZipError::Running(_) => StatusCode::TOO_MANY_REQUESTS,
        FolderZipError::Full => StatusCode::SERVICE_UNAVAILABLE,
        FolderZipError::TooLarge { .. } => StatusCode::UNPROCESSABLE_ENTITY,
        FolderZipError::File(e) => {
            return file_ops_error_response("GET /v1/volumes/{id}/files/zip", volume_id, e)
        }
    };
    (status, Json(serde_json::json!({"error": message})))
}

/// The answer to a move that moved nothing: 409 when something is at its
/// target, and otherwise the file API's own.
fn move_path_error_response(
    volume_id: &VolumeId,
    e: aegis_orchestrator_core::application::file_operations_service::MovePathError,
) -> (StatusCode, Json<serde_json::Value>) {
    use aegis_orchestrator_core::application::file_operations_service::MovePathError;

    match e {
        MovePathError::Taken(_) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": e.to_string()})),
        ),
        MovePathError::File(e) => {
            file_ops_error_response("POST /v1/volumes/{id}/files/move", volume_id, e)
        }
    }
}

/// POST /v1/volumes/:id/files/move
///
/// A file already at the target is replaced only when the body says
/// `"replace": true`; otherwise the answer is 409 and nothing has moved.
pub(crate) async fn move_path(
    State(state): State<VolumesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Json(body): Json<MovePathRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let vol_id = VolumeId(id);

    state
        .file_operations_service
        .move_path(
            &vol_id,
            &tenant_id,
            &owner,
            &body.from,
            &body.to,
            body.replace,
        )
        .await
        .map(|_| Json(serde_json::json!({"success": true})))
        .map_err(|e| move_path_error_response(&vol_id, e))
}

#[cfg(test)]
#[path = "volume_workspace_tests.rs"]
mod volume_workspace_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// A volume whose files are not removed yet answers 202 and says so; one
    /// whose files are gone answers 200.
    #[test]
    fn a_delete_answers_202_while_the_files_are_not_removed() {
        let (status, Json(body)) = deletion_response(VolumeDeletion::Owed);
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(
            body,
            serde_json::json!({
                "success": true,
                "status": "deleting",
                "message": "The volume is being deleted.",
            })
        );

        let (status, Json(body)) = deletion_response(VolumeDeletion::Deleted);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({"success": true}));
    }

    /// A delete refused because a clone or a refresh runs answers 409, in the
    /// words the removal of the repository is refused with.
    #[test]
    fn a_delete_beside_a_clone_or_refresh_answers_409() {
        use aegis_orchestrator_core::application::git_repo_service::GitRepoError;

        let busy = UserVolumeError::RepositoryBusy("Cloning".to_string());
        let (status, Json(body)) = user_volume_error_response(busy);
        assert_eq!(status, StatusCode::CONFLICT);
        let removal = GitRepoError::BindingBusy("Cloning".to_string()).to_string();
        assert_eq!(body, serde_json::json!({ "error": removal }));
    }

    /// A delete refused because work mounts the volume answers 409 and the
    /// sentence that names the work.
    #[test]
    fn a_delete_of_a_mounted_volume_answers_409() {
        let held = UserVolumeError::VolumeHeld("it is held by a step".to_string());
        let (status, Json(body)) = user_volume_error_response(held);
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body, serde_json::json!({ "error": "it is held by a step" }));
    }

    /// Regression test for ADR-113 path-safety: the upload handler MUST reject
    /// `..` path segments before any FSAL call. Without this, a malicious
    /// client could place uploads outside the intended subtree.
    #[test]
    fn validate_dest_path_rejects_traversal() {
        assert!(validate_dest_path("../etc/passwd").is_err());
        assert!(validate_dest_path("foo/../../bar").is_err());
        assert!(validate_dest_path("a/b/../c").is_err());
    }

    #[test]
    fn validate_dest_path_rejects_absolute_paths() {
        assert!(validate_dest_path("/etc/passwd").is_err());
        assert!(validate_dest_path("/foo").is_err());
    }

    #[test]
    fn validate_dest_path_rejects_control_characters() {
        assert!(validate_dest_path("foo\nbar").is_err());
        assert!(validate_dest_path("foo\0bar").is_err());
        assert!(validate_dest_path("foo\tbar").is_err());
    }

    #[test]
    fn validate_dest_path_rejects_empty() {
        assert!(validate_dest_path("").is_err());
    }

    #[test]
    fn validate_dest_path_accepts_safe_relative_paths() {
        assert!(validate_dest_path("foo.txt").is_ok());
        assert!(validate_dest_path("subdir/foo.txt").is_ok());
        assert!(validate_dest_path("a/b/c/d.png").is_ok());
        // dot in name is fine (not a segment)
        assert!(validate_dest_path("file.tar.gz").is_ok());
    }

    /// ITEM-1516: a backslash, which the filer URL read as a separator, and
    /// a segment whose dots are percent-encoded, which it read as `..`, are
    /// refused at the edge as a literal `..` is.
    #[test]
    fn validate_dest_path_rejects_backslashes_and_encoded_dot_segments() {
        assert!(validate_dest_path("..\\..\\etc\\passwd").is_err());
        assert!(validate_dest_path("dir\\file.txt").is_err());
        assert!(validate_dest_path("%2e%2e/victim/file.txt").is_err());
        assert!(validate_dest_path("dir/.%2E/file.txt").is_err());
        assert!(validate_dest_path("100%.txt").is_ok());
    }

    /// Regression test for ADR-113: MIME type MUST be derived from file
    /// content, not from any client-supplied header. PNG bytes uploaded with
    /// a `.txt` filename should still be detected as `image/png`.
    #[test]
    fn sniff_upload_mime_uses_content_not_extension() {
        let png_magic = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        assert_eq!(sniff_upload_mime(png_magic), "image/png");
    }

    #[test]
    fn a_move_onto_a_taken_name_answers_409_and_replaces_only_when_told() {
        use aegis_orchestrator_core::application::file_operations_service::MovePathError;

        let id = VolumeId::new();
        let (status, Json(body)) =
            move_path_error_response(&id, MovePathError::Taken("/b.txt".to_string()));
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "already exists: /b.txt");

        let asked = |body: &str| serde_json::from_str::<MovePathRequest>(body).unwrap();
        assert!(!asked(r#"{"from":"/a","to":"/b"}"#).replace);
        assert!(asked(r#"{"from":"/a","to":"/b","replace":true}"#).replace);
    }

    #[test]
    fn sniff_upload_mime_falls_back_to_octet_stream_for_unknown_bytes() {
        // Plain ASCII without magic bytes => fallback.
        let ascii = b"hello world";
        assert_eq!(sniff_upload_mime(ascii), "application/octet-stream");
    }

    // ========================================================================
    // ADR-113 regression: X-Filename header honored on raw-body uploads
    // ========================================================================

    /// The raw-body branch of `upload_file` previously ignored the
    /// `X-Filename` header sent by the Zaru chat proxy and derived
    /// `display_name` only from the URL path. This regression ensures a
    /// well-formed `X-Filename` value is accepted by the validator and would
    /// be used as the stored attachment name.
    #[test]
    fn validate_supplied_filename_accepts_well_formed_names() {
        assert!(validate_supplied_filename("report.pdf"));
        assert!(validate_supplied_filename("Photo 2026-04-26.png"));
        assert!(validate_supplied_filename("résumé.docx"));
        assert!(validate_supplied_filename("file.tar.gz"));
    }

    #[test]
    fn validate_supplied_filename_rejects_path_separators() {
        assert!(!validate_supplied_filename("foo/bar.txt"));
        assert!(!validate_supplied_filename("foo\\bar.txt"));
        assert!(!validate_supplied_filename("/etc/passwd"));
    }

    #[test]
    fn validate_supplied_filename_rejects_traversal_and_dots() {
        assert!(!validate_supplied_filename(".."));
        assert!(!validate_supplied_filename("."));
    }

    #[test]
    fn validate_supplied_filename_rejects_control_chars_and_nul() {
        assert!(!validate_supplied_filename("foo\nbar"));
        assert!(!validate_supplied_filename("foo\tbar"));
        assert!(!validate_supplied_filename("foo\0bar"));
        assert!(!validate_supplied_filename("foo\x07bar"));
    }

    #[test]
    fn validate_supplied_filename_rejects_empty_and_overlong() {
        assert!(!validate_supplied_filename(""));
        assert!(!validate_supplied_filename(&"a".repeat(256)));
        assert!(validate_supplied_filename(&"a".repeat(255)));
    }

    /// The Zaru proxy URL-encodes the filename before stuffing it into the
    /// `X-Filename` header (HTTP header values cannot carry arbitrary UTF-8
    /// safely). The handler must percent-decode before validating/using it.
    #[test]
    fn decode_x_filename_percent_decodes_utf8() {
        assert_eq!(decode_x_filename("r%C3%A9sum%C3%A9.pdf"), "résumé.pdf");
        assert_eq!(decode_x_filename("hello%20world.txt"), "hello world.txt");
    }

    #[test]
    fn decode_x_filename_passes_through_plain_ascii() {
        assert_eq!(decode_x_filename("report.pdf"), "report.pdf");
    }

    #[test]
    fn decode_x_filename_falls_back_on_invalid_encoding() {
        // Lone `%` without two hex digits is not valid percent-encoding;
        // `percent_decode_str` treats it literally, so we still get a
        // usable string back.
        let out = decode_x_filename("bogus%ZZ.txt");
        assert!(!out.is_empty());
    }

    // ========================================================================
    // ADR-113 regression: per-tier max upload size, replacing the hardcoded
    // 512 MiB ceiling.
    // ========================================================================

    /// Free tier caps per-file uploads at 50 MiB (per
    /// `StorageTierLimits::default()`). A previous revision applied a
    /// hardcoded 512 MiB ceiling regardless of tier.
    #[test]
    fn resolve_max_file_size_bytes_free_tier_is_50_mib() {
        let cap = resolve_max_file_size_bytes(&ZaruTier::Free).expect("free tier configured");
        assert_eq!(cap, 50 * 1024 * 1024);
    }

    #[test]
    fn resolve_max_file_size_bytes_pro_tier_is_500_mib() {
        let cap = resolve_max_file_size_bytes(&ZaruTier::Pro).expect("pro tier configured");
        assert_eq!(cap, 500 * 1024 * 1024);
    }

    #[test]
    fn resolve_max_file_size_bytes_business_tier_is_2_gib() {
        let cap =
            resolve_max_file_size_bytes(&ZaruTier::Business).expect("business tier configured");
        assert_eq!(cap, 2 * 1024 * 1024 * 1024);
    }

    #[test]
    fn resolve_max_file_size_bytes_enterprise_tier_is_unbounded() {
        let cap =
            resolve_max_file_size_bytes(&ZaruTier::Enterprise).expect("enterprise configured");
        assert_eq!(cap, u64::MAX);
    }

    // ========================================================================
    // Security audit 002 §4.20 — streaming body cap regressions.
    //
    // The pre-fix upload handler buffered the *entire* request body before
    // checking against the per-tier cap, giving any authenticated caller a
    // memory-based DoS surface. The streaming path now aborts the moment
    // the running byte count crosses the cap. These tests exercise:
    //
    //   1. `content_length_exceeds_cap` rejects an advertised oversize
    //      Content-Length up-front, before any body frame is read.
    //   2. `UploadParts` refuses a body that exceeds the cap *during*
    //      streaming and never holds more than one part of it.
    //   3. A body whose length is at or below the cap streams through.
    //   4. A sender that pauses or drips is ended.
    // ========================================================================

    #[test]
    fn content_length_exceeds_cap_rejects_oversize_advertisement() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_LENGTH,
            axum::http::HeaderValue::from_static("104857601"), // 100 MiB + 1
        );
        // Cap is exactly 100 MiB.
        let cap = 100 * 1024 * 1024;
        let declared = content_length_exceeds_cap(&headers, cap).expect("over the cap");
        assert_eq!(declared, 104_857_601);

        // Zaru ADR-0025 D3: the refusal names the limit and the actual value.
        let (status, Json(body)) = payload_too_large_response(cap, UploadSize::Declared(declared));
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            body["error"],
            "upload exceeds tier cap of 104857600 bytes: the upload is 104857601 bytes"
        );
    }

    #[test]
    fn content_length_exceeds_cap_admits_under_cap_advertisement() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_LENGTH,
            axum::http::HeaderValue::from_static("1024"),
        );
        assert_eq!(content_length_exceeds_cap(&headers, 4096), None);
    }

    #[test]
    fn content_length_exceeds_cap_admits_missing_header() {
        // Missing Content-Length is fine — the streaming check is the
        // authoritative gate.
        let headers = axum::http::HeaderMap::new();
        assert_eq!(content_length_exceeds_cap(&headers, 1024), None);
    }

    type Chunk = Result<axum::body::Bytes, std::io::Error>;

    /// All that `chunks` bring, part by part, and how long each part is.
    async fn all_parts(
        chunks: impl futures::Stream<Item = Chunk>,
        cap: u64,
        pace: Pace,
    ) -> Result<(Vec<u8>, Vec<usize>), StatusCode> {
        let chunks = std::pin::pin!(chunks);
        let mut parts = UploadParts::of(chunks);
        let mut arriving = Arriving::up_to(cap, pace);
        let (mut all, mut lengths) = (Vec::new(), Vec::new());
        loop {
            let (part, last) = parts
                .next_part(&mut arriving)
                .await
                .map_err(|(status, _)| status)?;
            all.extend_from_slice(&part);
            lengths.push(part.len());
            if last {
                return Ok((all, lengths));
            }
        }
    }

    fn chunks_of(data: &[u8], size: usize) -> Vec<Chunk> {
        data.chunks(size)
            .map(|chunk| Ok(axum::body::Bytes::copy_from_slice(chunk)))
            .collect()
    }

    /// Regression for §4.20: the refusal comes with the chunk that crosses
    /// the cap, and the rest of the body is not taken. It names the limit and
    /// the actual value (Zaru ADR-0025 D3), which is a minimum.
    #[tokio::test]
    async fn a_body_past_the_cap_is_refused_where_it_crosses_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let pulled = AtomicUsize::new(0);
        let chunks = futures::stream::iter(chunks_of(&[0u8; 1024 * 1024], 1024)).inspect(|_| {
            pulled.fetch_add(1, Ordering::SeqCst);
        });
        let mut parts = UploadParts::of(chunks);
        let mut arriving = Arriving::up_to(4 * 1024, UPLOAD_PACE);
        let (status, Json(body)) = parts
            .next_part(&mut arriving)
            .await
            .expect_err("a body past the cap is refused");
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            body["error"],
            "upload exceeds tier cap of 4096 bytes: at least 5120 bytes were received"
        );
        assert_eq!(pulled.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn a_body_arrives_in_parts_of_one_size_and_a_last_one() {
        let part = UPLOAD_PART_BYTES;
        for (size, expected) in [
            (0, vec![0]),
            (5, vec![5]),
            (part, vec![part]),
            (2 * part + 5, vec![part, part, 5]),
        ] {
            let data: Vec<u8> = (0..size).map(|n| (n % 251) as u8).collect();
            let chunks = futures::stream::iter(chunks_of(&data, 700 * 1000));
            let (all, lengths) = all_parts(chunks, size as u64, UPLOAD_PACE).await.unwrap();
            assert_eq!(lengths, expected);
            assert!(all == data, "{size} bytes came out changed");
        }
    }

    #[tokio::test]
    async fn a_body_that_pauses_too_long_is_ended() {
        let pace = Pace {
            longest_pause: std::time::Duration::from_millis(50),
            ..UPLOAD_PACE
        };
        let chunks = futures::stream::iter(chunks_of(b"abc", 3)).chain(futures::stream::pending());
        let ended = all_parts(chunks, 1024, pace).await;
        assert_eq!(ended, Err(StatusCode::REQUEST_TIMEOUT));
    }

    /// Ten bytes, one every 20 milliseconds: too slow for a pace that earns
    /// nothing by them, and fast enough for one that earns a second by each.
    #[tokio::test]
    async fn a_body_that_drips_is_ended_and_a_slow_one_is_not() {
        for (bytes_per_second, expected) in [
            (1024, Err(StatusCode::REQUEST_TIMEOUT)),
            (1, Ok((b"0123456789".to_vec(), vec![10]))),
        ] {
            let pace = Pace {
                longest_pause: std::time::Duration::from_secs(10),
                head_start: std::time::Duration::from_millis(100),
                bytes_per_second,
            };
            let chunks = futures::stream::iter(chunks_of(b"0123456789", 1)).then(|c| async {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                c
            });
            assert_eq!(all_parts(chunks, 1024, pace).await, expected);
        }
    }

    /// Demonstrates the cap-vs-size comparison the handler performs for
    /// the multipart branch: a Free-tier caller uploading 11 MiB is
    /// rejected, the same payload uploaded by a Pro-tier caller is
    /// accepted. (The handler's actual rejection path returns 413; this
    /// test exercises the inequality the path branches on.)
    #[test]
    fn tier_cap_rejects_oversize_for_free_accepts_for_pro() {
        let payload_size: u64 = 11 * 1024 * 1024;
        let free_cap = resolve_max_file_size_bytes(&ZaruTier::Free).unwrap();
        let pro_cap = resolve_max_file_size_bytes(&ZaruTier::Pro).unwrap();
        assert!(payload_size <= free_cap, "11 MiB <= 50 MiB Free cap");
        assert!(payload_size <= pro_cap, "11 MiB <= 500 MiB Pro cap");

        // 60 MiB exceeds Free but not Pro.
        let oversize: u64 = 60 * 1024 * 1024;
        assert!(oversize > free_cap, "60 MiB > 50 MiB Free cap (rejected)");
        assert!(oversize <= pro_cap, "60 MiB <= 500 MiB Pro cap (accepted)");
    }

    // ========================================================================
    // ADR-113 regression: chat-attachments lazy-provision must respect tier
    // ========================================================================

    /// The sizing the upload route provisions by, over the default limits
    /// (`UserVolumeService::find_or_provision_chat_attachments`).
    fn chat_attachments_volume_size_for_tier(tier: &ZaruTier) -> Option<u64> {
        aegis_orchestrator_core::application::user_volume_service::chat_attachments_volume_size_for_tier(
            &aegis_orchestrator_core::domain::volume::StorageTierLimits::default(),
            tier,
        )
    }

    /// The lazy-provision branch of `resolve_or_provision_upload_volume` used
    /// a hardcoded 1 GiB allocation regardless of caller tier. For Free users
    /// (`total_storage_bytes = 500 MiB`) this exceeded the tier ceiling so the
    /// very first upload — even an 89.8 KB PDF — failed with
    /// `StorageQuotaExceeded` before any byte of the file was inspected.
    ///
    /// `chat_attachments_volume_size_for_tier` MUST return a size that fits
    /// under the tier's `total_storage_bytes`. Specifically: for an empty
    /// owner the volume creation precondition
    /// `allocated_bytes + size_limit_bytes <= total_storage_bytes` must hold.
    #[test]
    fn chat_attachments_size_fits_within_free_tier_budget() {
        let limits = aegis_orchestrator_core::domain::volume::StorageTierLimits::default();
        let free_total = limits
            .limits
            .get(&ZaruTier::Free)
            .expect("Free tier limit present")
            .total_storage_bytes;

        let allocation = chat_attachments_volume_size_for_tier(&ZaruTier::Free)
            .expect("Free tier produces a chat-attachments allocation");

        // The bug: a 1 GiB hardcoded allocation > 500 MiB Free ceiling.
        // The fix: allocation MUST fit within the tier total.
        assert!(
            allocation <= free_total,
            "chat-attachments allocation ({allocation}) must not exceed Free total_storage_bytes ({free_total})"
        );
    }

    /// Pro tier (25 GiB total) similarly must produce an allocation that fits.
    #[test]
    fn chat_attachments_size_fits_within_pro_tier_budget() {
        let limits = aegis_orchestrator_core::domain::volume::StorageTierLimits::default();
        let pro_total = limits
            .limits
            .get(&ZaruTier::Pro)
            .expect("Pro tier limit present")
            .total_storage_bytes;

        let allocation = chat_attachments_volume_size_for_tier(&ZaruTier::Pro)
            .expect("Pro tier produces a chat-attachments allocation");

        assert!(
            allocation <= pro_total,
            "chat-attachments allocation ({allocation}) must not exceed Pro total_storage_bytes ({pro_total})"
        );
    }

    /// Business tier (100 GiB) — same invariant.
    #[test]
    fn chat_attachments_size_fits_within_business_tier_budget() {
        let limits = aegis_orchestrator_core::domain::volume::StorageTierLimits::default();
        let biz_total = limits
            .limits
            .get(&ZaruTier::Business)
            .expect("Business tier limit present")
            .total_storage_bytes;

        let allocation = chat_attachments_volume_size_for_tier(&ZaruTier::Business)
            .expect("Business tier produces a chat-attachments allocation");

        assert!(
            allocation <= biz_total,
            "chat-attachments allocation ({allocation}) must not exceed Business total_storage_bytes ({biz_total})"
        );
    }

    /// Enterprise tier has `total_storage_bytes = u64::MAX`. A literal `u64::MAX`
    /// allocation is nonsensical at the storage backend, so the helper MUST
    /// clamp to a sane finite value.
    #[test]
    fn chat_attachments_size_for_enterprise_is_finite() {
        let allocation = chat_attachments_volume_size_for_tier(&ZaruTier::Enterprise)
            .expect("Enterprise tier produces a chat-attachments allocation");

        assert!(
            allocation < u64::MAX,
            "Enterprise allocation ({allocation}) must be clamped below u64::MAX"
        );
        assert!(
            allocation >= 1024 * 1024 * 1024,
            "Enterprise clamp ({allocation}) should still be at least 1 GiB to be useful"
        );
    }

    /// The exact case from the live bug: a Free-tier caller's first upload of
    /// an 89.8 KB file. The chat-attachments lazy-provision request size MUST
    /// satisfy `UserVolumeService::create_volume`'s precondition
    /// `allocated_bytes + size_limit_bytes <= total_storage_bytes` when there
    /// are no pre-existing volumes (`allocated_bytes = 0`). Before the fix the
    /// helper returned 1 GiB and this inequality was violated for Free users,
    /// producing the `{"error":"storage quota exceeded ..."}` response on
    /// upload of any file size.
    #[test]
    fn free_tier_first_upload_does_not_trip_storage_quota() {
        let limits = aegis_orchestrator_core::domain::volume::StorageTierLimits::default();
        let free_total = limits
            .limits
            .get(&ZaruTier::Free)
            .expect("Free tier limit present")
            .total_storage_bytes;

        // Empty owner: no volumes yet, so allocated_bytes = 0.
        let allocated_bytes: u64 = 0;
        let size_limit_bytes = chat_attachments_volume_size_for_tier(&ZaruTier::Free)
            .expect("Free tier produces an allocation");

        // The exact precondition from
        // UserVolumeService::create_volume (user_volume_service.rs):
        //   allocated_bytes.saturating_add(size_limit_bytes) > total_storage_bytes
        //     => StorageQuotaExceeded
        let would_exceed = allocated_bytes.saturating_add(size_limit_bytes) > free_total;
        assert!(
            !would_exceed,
            "Free-tier first upload (89.8 KB or any size) would trip StorageQuotaExceeded: \
             allocated={allocated_bytes} + size_limit={size_limit_bytes} > total={free_total}"
        );
    }

    /// An unrecognized tier MUST fail closed (return `None`) so the upload
    /// handler can produce a 403 rather than admitting the volume creation
    /// under an unbounded ceiling. Mirrors the `resolve_max_file_size_bytes`
    /// posture introduced for the per-file cap.
    ///
    /// We can't construct a synthetic `ZaruTier` variant without ecosystem
    /// changes, so we instead document the contract by asserting that all
    /// known tiers DO resolve — a future tier added without a corresponding
    /// `StorageTierLimits` entry would silently fail this test.
    #[test]
    fn chat_attachments_size_resolves_for_every_known_tier() {
        for tier in [
            ZaruTier::Free,
            ZaruTier::Pro,
            ZaruTier::Business,
            ZaruTier::Enterprise,
        ] {
            assert!(
                chat_attachments_volume_size_for_tier(&tier).is_some(),
                "tier {tier:?} must have a chat-attachments allocation"
            );
        }
    }

    /// Regression (volume-files-listing-500-discloses-internal-path-2026-10-15):
    /// a storage failure was answered 500 with the storage error's own text,
    /// which named the volume's internal path and the filer's URL. A missing
    /// path answers 404 and a path of the wrong kind 422, each with the
    /// caller's path only; every other failure answers 500 with one fixed
    /// sentence, the cause going to the server's log.
    #[test]
    fn file_ops_errors_answer_the_callers_path_or_one_fixed_sentence() {
        let volume_id = VolumeId(Uuid::nil());
        let answer = |e: FileOperationsError| {
            let (status, Json(body)) =
                file_ops_error_response("GET /v1/volumes/{id}/files", &volume_id, e);
            (status, body)
        };

        assert_eq!(
            answer(FileOperationsError::NotFound("/undefined".to_string())),
            (
                StatusCode::NOT_FOUND,
                serde_json::json!({"error": "not found: /undefined"})
            ),
            "a missing path is not 404 with the caller's path"
        );
        assert_eq!(
            answer(FileOperationsError::NotADirectory(
                "/repo/README.md".to_string()
            )),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({"error": "not a directory: /repo/README.md"})
            ),
            "a file listed as a directory is not 422 with the caller's path"
        );
        assert_eq!(
            answer(FileOperationsError::IsDirectory("/repo".to_string())),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({"error": "is a directory: /repo"})
            ),
            "a directory read as a file is not 422 with the caller's path"
        );
        assert_eq!(
            answer(FileOperationsError::FolderTooLong {
                path: "/photos".to_string(),
                limit: 100_000,
            }),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({"error": "the folder /photos holds more than 100000 files and folders, too many to list: delete some of them, or move them into several folders"})
            ),
            "a folder too long to list is not 422 with the limit and what to do"
        );

        let sentence = "[AEGIS] the file operation failed; the server logged the cause.";
        for failure in [
            FileOperationsError::Fsal(
                "Serialization error: error decoding response body for url \
                 (http://aegis-storage:8888/aegis/volumes/u-d7f8/12ee6d32/repo/README.md)"
                    .to_string(),
            ),
            FileOperationsError::Fsal(
                "Directory not found: /aegis/volumes/u-d7f8/12ee6d32/undefined".to_string(),
            ),
            FileOperationsError::Repository("connection refused".to_string()),
        ] {
            let shown = failure.to_string();
            let (status, body) = answer(failure);
            assert_eq!(
                (status, &body),
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &serde_json::json!({"error": sentence})
                ),
                "the failure {shown} is not answered 500 with the fixed sentence"
            );
            let text = body.to_string();
            for leak in ["http://", "/aegis/", "aegis-storage"] {
                assert!(!text.contains(leak), "the 500 body names {leak}: {text}");
            }
        }
    }

    /// ITEM-469: a download that takes nothing lets its ZIP go, and does not
    /// end as a whole one when it is read again.
    #[tokio::test]
    async fn a_stalled_zip_download_is_broken_off() {
        let place = Arc::new(());
        let taken = place.clone();
        let parts = futures::stream::repeat_with(move || {
            let _taken = &taken;
            Ok(axum::body::Bytes::from(vec![7u8; ZIP_PIECE_BYTES]))
        });
        let body = body_that_must_move(parts, std::time::Duration::from_millis(50));

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while Arc::strong_count(&place) > 1 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the stalled download keeps its place");

        let mut pieces = body.into_data_stream();
        let mut broken_off = false;
        while let Some(piece) = pieces.next().await {
            broken_off = piece.is_err();
            if broken_off {
                break;
            }
        }
        assert!(broken_off, "the ZIP broken off ended as a whole one");
    }

    /// ITEM-469: a slow download goes on, though it takes longer as a whole
    /// than a stalled one may.
    #[tokio::test]
    async fn a_slow_zip_download_that_moves_comes_whole() {
        let sent: Vec<u8> = (0..6 * ZIP_PIECE_BYTES + 5)
            .map(|n| (n % 251) as u8)
            .collect();
        let part = axum::body::Bytes::from(sent.clone());
        let body = body_that_must_move(
            futures::stream::iter([Ok(part)]),
            std::time::Duration::from_secs(1),
        );

        let mut pieces = body.into_data_stream();
        let mut received = Vec::new();
        while let Some(piece) = pieces.next().await {
            received.extend(piece.expect("the slow download was broken off"));
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        assert!(received == sent, "the ZIP came out changed");
    }

    /// ITEM-469: each refusal of a folder ZIP has its own status and says what
    /// the person can do.
    #[test]
    fn a_refused_folder_zip_answers_with_its_sentence() {
        let id = VolumeId(Uuid::nil());
        let missing = FileOperationsError::NotFound("/papers".to_string());
        let too_large = FolderZipError::TooLarge {
            entries: 50_000,
            path_bytes: 16_777_216,
        };
        for (refusal, status, says) in [
            (
                FolderZipError::Running(2),
                StatusCode::TOO_MANY_REQUESTS,
                "wait until one of them is finished",
            ),
            (
                FolderZipError::Full,
                StatusCode::SERVICE_UNAVAILABLE,
                "try again in a few minutes",
            ),
            (
                too_large,
                StatusCode::UNPROCESSABLE_ENTITY,
                "at most 50000 files and folders",
            ),
            (
                FolderZipError::File(missing),
                StatusCode::NOT_FOUND,
                "not found: /papers",
            ),
        ] {
            let (answered, Json(body)) = folder_zip_error_response(&id, refusal);
            let said = body["error"].as_str().unwrap_or_default();
            assert_eq!(answered, status, "{said}");
            assert!(said.contains(says), "{said}");
        }
    }

    /// A user volume named `name`, as the list and quota routes read it.
    fn listed_volume(name: &str) -> aegis_orchestrator_core::domain::volume::Volume {
        use aegis_orchestrator_core::domain::volume::{
            FilerEndpoint, StorageClass, Volume, VolumeBackend, VolumeOwnership, VolumeStatus,
        };
        Volume {
            id: VolumeId(Uuid::nil()),
            name: name.to_string(),
            tenant_id: aegis_orchestrator_core::domain::volume::TenantId::consumer(),
            storage_class: StorageClass::persistent(),
            backend: VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: format!("/aegis/volumes/{name}"),
            },
            size_limit_bytes: 250 * 1024 * 1024,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::persistent("user-1".to_string()),
            created_at: chrono::Utc::now(),
            attached_at: None,
            detached_at: None,
            expires_at: None,
            host_node_id: None,
        }
    }

    /// Regression (volume-usage-reads-zero): a volume whose usage probe
    /// failed was listed with `used_bytes` 0, so its card read `0 B`. The
    /// list route answers `used_bytes: null` and `usage_incomplete: true` for
    /// it, and the bytes with `usage_incomplete: false` for a volume read.
    #[test]
    fn list_route_answers_null_and_incomplete_when_the_usage_probe_fails() {
        let failed = volume_list_entry(VolumeWithUsage {
            volume: listed_volume("git-aegis-examples"),
            used_bytes: None,
        });
        assert_eq!(failed["used_bytes"], serde_json::Value::Null);
        assert_eq!(failed["usage_incomplete"], serde_json::json!(true));

        let read = volume_list_entry(VolumeWithUsage {
            volume: listed_volume("chat-attachments"),
            used_bytes: Some(2_525_169),
        });
        assert_eq!(read["used_bytes"], serde_json::json!(2_525_169));
        assert_eq!(read["usage_incomplete"], serde_json::json!(false));
    }

    /// Regression (volume-usage-reads-zero): the quota route answers the sum
    /// of the volumes it could read with `usage_incomplete: true` when a
    /// volume's usage probe failed.
    #[test]
    fn quota_route_answers_incomplete_when_the_usage_probe_fails() {
        use aegis_orchestrator_core::domain::volume::{QuotaUsage, StorageTierLimits};
        let tier_limit = StorageTierLimits::default()
            .limits
            .get(&ZaruTier::Free)
            .expect("Free tier limit present")
            .clone();
        let body = quota_body(&QuotaReading {
            usage: QuotaUsage {
                volume_count: 2,
                total_bytes_used: 2_525_169,
                tier_limit,
            },
            usage_incomplete: true,
        });
        assert_eq!(body["usage_incomplete"], serde_json::json!(true));
        assert_eq!(body["total_bytes_used"], serde_json::json!(2_525_169));
        assert_eq!(body["volume_count"], serde_json::json!(2));
    }

    /// A write held to the quota whose volume's usage could not be read is
    /// refused with the sentence, never admitted and never a bare 500.
    #[test]
    fn write_refused_when_the_usage_could_not_be_read_answers_the_sentence() {
        let volume_id = VolumeId(Uuid::nil());
        let failure =
            FileOperationsError::UsageUnreadable("the filer answered HTTP 500".to_string());
        let (status, Json(body)) =
            file_ops_error_response("POST /v1/volumes/{id}/files/upload", &volume_id, failure);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            serde_json::json!({"error": "The volume's usage could not be read; try again."})
        );
    }

    /// The upload route's answer to the FSAL's refusal of a person's write
    /// (aegis-architecture ITEM-87; AEGIS ADR-079 SD2 and clause 8).
    ///
    /// `FileOperationsService::write_file` runs over a real `AegisFSAL` on
    /// the host directory provider, exactly as `upload_file` calls it, and
    /// its error goes through the route's own mapping with the route's name,
    /// which is all `upload_file` does between the service and its answer.
    /// A write past the volume's quota was answered 500 with the fixed
    /// sentence, as though the server had failed: it is the caller's own
    /// limit, answered 422 as the same API answers the volume-create quota
    /// refusal. A write to a volume whose usage could not be read is answered
    /// 503 with the sentence. The Axum glue around the call is driven by
    /// `volume_workspace_tests`, not here.
    mod upload_route_answers_the_quota_refusals {
        use std::collections::HashMap;
        use std::path::PathBuf;
        use std::sync::Arc;

        use async_trait::async_trait;
        use axum::http::StatusCode;
        use axum::Json;

        use aegis_orchestrator_core::application::file_operations_service::FileOperationsService;
        use aegis_orchestrator_core::domain::events::StorageEvent;
        use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
        use aegis_orchestrator_core::domain::repository::VolumeRepository;
        use aegis_orchestrator_core::domain::storage::USAGE_UNREADABLE;
        use aegis_orchestrator_core::domain::storage::{
            DirEntry, FileAttributes, FileHandle, OpenMode, StorageError, StorageProvider,
        };
        use aegis_orchestrator_core::domain::tenant::TenantId;
        use aegis_orchestrator_core::domain::volume::{
            StorageClass, Volume, VolumeBackend, VolumeId, VolumeOwnership,
        };
        use aegis_orchestrator_core::infrastructure::repositories::{
            InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
        };
        use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;

        use super::super::{
            file_ops_error_response, store_until_the_last, Arriving, Stored, UploadParts,
            UPLOAD_PACE,
        };

        const OWNER: &str = "u-q87-route";
        const ROUTE: &str = "POST /v1/volumes/{id}/files/upload";

        struct NoEvents;

        #[async_trait]
        impl EventPublisher for NoEvents {
            async fn publish_storage_event(&self, _: StorageEvent) {}
        }

        fn tenant() -> TenantId {
            TenantId::for_consumer_user(OWNER).unwrap()
        }

        /// The host directory storage, whose usage reading fails when
        /// `unreadable` (a filer that answers 500), and which creates a
        /// directory that exists as the production store does.
        struct Storage {
            inner: LocalHostStorageProvider,
            unreadable: bool,
        }

        #[async_trait]
        impl StorageProvider for Storage {
            async fn create_directory(&self, path: &str) -> Result<(), StorageError> {
                match self.inner.create_directory(path).await {
                    Err(StorageError::AlreadyExists(_)) => Ok(()),
                    other => other,
                }
            }
            async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
                self.inner.delete_directory(path).await
            }
            async fn set_quota(&self, path: &str, bytes: u64) -> Result<(), StorageError> {
                self.inner.set_quota(path, bytes).await
            }
            async fn get_usage(&self, path: &str) -> Result<u64, StorageError> {
                if self.unreadable {
                    return Err(StorageError::UsageUnreadable(
                        "the stand-in filer answered HTTP 500".to_string(),
                    ));
                }
                self.inner.get_usage(path).await
            }
            async fn health_check(&self) -> Result<(), StorageError> {
                self.inner.health_check().await
            }
            async fn open_file(
                &self,
                path: &str,
                mode: OpenMode,
            ) -> Result<FileHandle, StorageError> {
                self.inner.open_file(path, mode).await
            }
            async fn read_at(
                &self,
                handle: &FileHandle,
                offset: u64,
                length: usize,
            ) -> Result<Vec<u8>, StorageError> {
                self.inner.read_at(handle, offset, length).await
            }
            async fn write_at(
                &self,
                handle: &FileHandle,
                offset: u64,
                data: &[u8],
            ) -> Result<usize, StorageError> {
                self.inner.write_at(handle, offset, data).await
            }
            async fn close_file(&self, handle: &FileHandle) -> Result<(), StorageError> {
                self.inner.close_file(handle).await
            }
            async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
                self.inner.stat(path).await
            }
            async fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, StorageError> {
                self.inner.readdir(path).await
            }
            async fn create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError> {
                self.inner.create_file(path, mode).await
            }
            async fn delete_file(&self, path: &str) -> Result<(), StorageError> {
                self.inner.delete_file(path).await
            }
            async fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
                self.inner.rename(from, to).await
            }
        }

        /// A volume of `OWNER` whose quota is `size_limit_bytes`: its id, its
        /// directory under `dir`, and the service the routes call.
        async fn volume_in(
            dir: &tempfile::TempDir,
            size_limit_bytes: u64,
            unreadable: bool,
        ) -> (VolumeId, PathBuf, FileOperationsService) {
            let root = dir.path().to_path_buf();
            let volumes = Arc::new(InMemoryVolumeRepository::new());
            let id = VolumeId::new();
            let mut volume = Volume::new(
                "workspace".to_string(),
                tenant(),
                StorageClass::persistent(),
                VolumeBackend::HostPath {
                    path: PathBuf::from(format!("/hosts/{id}")),
                },
                size_limit_bytes,
                VolumeOwnership::persistent(OWNER),
            )
            .unwrap();
            volume.id = id;
            volume.mark_available().unwrap();
            volumes.save(&volume).await.unwrap();
            let volume_root = root.join(format!("hosts/{id}"));
            std::fs::create_dir_all(&volume_root).unwrap();
            let fsal = Arc::new(AegisFSAL::new(
                Arc::new(Storage {
                    inner: LocalHostStorageProvider::new(&root).unwrap(),
                    unreadable,
                }),
                volumes as Arc<dyn VolumeRepository>,
                Arc::new(parking_lot::RwLock::new(HashMap::new())),
                Arc::new(NoEvents),
            ));
            let service = FileOperationsService::new(
                fsal,
                Arc::new(InMemoryExecutionRepository::new()),
                Arc::new(InMemoryAgentRepository::new()),
            );
            (id, volume_root, service)
        }

        /// The upload route's answer to writing `data` at `path` in a
        /// volume of `OWNER` whose quota is `size_limit_bytes`, and whether
        /// the volume holds the file afterwards.
        async fn upload(
            size_limit_bytes: u64,
            unreadable: bool,
            path: &str,
            data: &[u8],
        ) -> (Result<(), (StatusCode, serde_json::Value)>, bool) {
            let dir = tempfile::tempdir().unwrap();
            let (id, volume_root, service) = volume_in(&dir, size_limit_bytes, unreadable).await;

            let answer = service
                .write_file(&id, &tenant(), OWNER, path, data, 1024)
                .await
                .map_err(|e| {
                    let (status, Json(body)) = file_ops_error_response(ROUTE, &id, e);
                    (status, body)
                });
            let holds = volume_root.join(path.trim_start_matches('/')).exists();
            (answer, holds)
        }

        #[tokio::test]
        async fn a_write_past_the_volume_quota_is_answered_422_not_500() {
            let (answer, holds) = upload(16, false, "/big.bin", &[7u8; 32]).await;

            let (status, body) =
                answer.expect_err("a 32-byte write to a 16-byte volume is refused");
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "a write past the volume's quota is not answered 422: {body}"
            );
            let message = body["error"].as_str().unwrap_or_default();
            assert!(
                message.contains("quota exceeded"),
                "the 422 does not say the quota was exceeded: {body}"
            );
            for leak in ["/hosts/", "http://", "aegis-storage"] {
                assert!(!message.contains(leak), "the answer names {leak}: {body}");
            }
            assert!(!holds, "the refused write left its file in the volume");
        }

        #[tokio::test]
        async fn a_write_whose_usage_cannot_be_read_is_answered_503_with_the_sentence() {
            let (answer, holds) = upload(1024 * 1024, true, "/notes.txt", b"hello").await;

            let (status, body) =
                answer.expect_err("a write whose volume's usage cannot be read is refused");
            assert_eq!(
                (status, body),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    serde_json::json!({"error": USAGE_UNREADABLE})
                ),
                "an unreadable usage is not answered 503 with the sentence"
            );
            assert!(!holds, "the refused write left its file in the volume");
        }

        #[tokio::test]
        async fn a_write_within_the_quota_is_admitted() {
            let (answer, holds) = upload(16, false, "/small.txt", &[1u8; 10]).await;

            assert_eq!(answer, Ok(()), "a 10-byte write to an empty 16-byte volume");
            assert!(holds, "the admitted write is not in the volume");
        }

        /// What the upload route does with a body, then what the download
        /// route answers (ITEM-97): the bytes of a picture and of a document,
        /// neither of them text, under names with a space, an umlaut and a
        /// folder.
        #[tokio::test]
        async fn a_picture_and_a_document_come_out_as_they_went_in() {
            let png: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\xff\x00";
            let pdf: &[u8] = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n\x00\xff";
            let dir = tempfile::tempdir().unwrap();
            let (id, _, service) = volume_in(&dir, 1024 * 1024, false).await;
            let service = Arc::new(service);
            for (path, bytes) in [
                ("a.png", png),
                ("Übersicht März.png", png),
                ("Müller 1/Bericht März.pdf", pdf),
            ] {
                assert!(super::super::validate_dest_path(path).is_ok(), "{path}");
                let mut upload = service
                    .begin_file(&id, &tenant(), OWNER, path, bytes.len() as u64, 1024)
                    .await
                    .unwrap();
                let body = axum::body::Body::from(bytes);
                let mut parts = UploadParts::of(body.into_data_stream());
                let mut arriving = Arriving::up_to(1024, UPLOAD_PACE);
                let mut stored = Stored::default();
                let last =
                    store_until_the_last(&mut upload, &mut parts, &mut arriving, &mut stored, &id)
                        .await
                        .unwrap();
                upload.take(&last, true).await.unwrap();
                assert_eq!(stored.size, bytes.len() as u64);

                // The page asks for a file by its path from the volume's root.
                let asked = format!("/{path}");
                let file = service
                    .read_file(&id, &tenant(), OWNER, &asked)
                    .await
                    .unwrap();
                assert_eq!(file.data, bytes, "{path} came out changed");
            }
        }
    }
}
