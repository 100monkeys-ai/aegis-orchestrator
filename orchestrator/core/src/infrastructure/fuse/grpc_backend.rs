// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! GrpcFsalBackend — remote FSAL backend via gRPC (ADR-107)
//!
//! Implements `FsalBackend` by calling the orchestrator's `FsalService`
//! over gRPC. Used by the host-side FUSE daemon when running as a separate
//! process from the orchestrator.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** gRPC client adapter for the FsalBackend trait

use std::time::Duration;

use async_trait::async_trait;
use tonic::transport::Channel;

use crate::domain::execution::ExecutionId;
use crate::domain::fsal::{AegisFileHandle, FsalAccessPolicy, FsalError};
use crate::domain::storage::{DirEntry, FileAttributes, FileType, StorageError};
use crate::domain::volume::VolumeId;
use crate::infrastructure::aegis_runtime_proto::{
    fsal_service_client::FsalServiceClient, FsalAccessPolicy as ProtoPolicy,
    FsalCreateFileRequest as ProtoCreateFile, FsalGetattrRequest, FsalLookupRequest,
    FsalMutateRequest, FsalReadRequest, FsalReaddirRequest, FsalRenameRequest, FsalSetModeRequest,
    FsalSyncRequest, FsalTruncateRequest, FsalWriteRequest,
};

use super::fsal_backend::FsalBackend;

/// Timeout applied to every outbound FSAL gRPC call. Prevents fuser OS threads
/// from parking indefinitely when the FSAL service becomes unresponsive, which
/// would exhaust the thread pool and starve the tokio runtime.
const GRPC_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a call that changes nothing (a stat, a lookup, a listing, a
/// read) is sent before the mount answers an error, and the wait before the
/// second time; each further wait is four times as long: 0.1, 0.4 and 1.6
/// seconds. A call that got no answer within [`GRPC_CALL_TIMEOUT`] is not
/// sent again.
const READ_TRIES: usize = 4;
const READ_FIRST_WAIT: Duration = Duration::from_millis(100);

/// gRPC-backed FSAL backend for the host-side FUSE daemon.
///
/// Connects to the orchestrator's `FsalService` and translates domain
/// types to/from protobuf messages.
pub struct GrpcFsalBackend {
    client: FsalServiceClient<Channel>,
}

impl GrpcFsalBackend {
    /// Create a new gRPC backend connected to the given orchestrator endpoint:
    /// an address, or the orchestrator's socket file as `unix:///path`. A
    /// socket is opened by its path at the first call and after each lost
    /// connection, so the orchestrator may start later than its caller.
    pub async fn connect(endpoint: &str) -> Result<Self, tonic::transport::Error> {
        let on_socket = endpoint.starts_with("unix:");
        // `Channel::from_shared` reads a plain URI and takes no socket file.
        let endpoint = tonic::transport::Endpoint::from_shared(endpoint.to_string())?
            .connect_timeout(Duration::from_secs(5))
            .http2_keep_alive_interval(Duration::from_secs(15))
            .keep_alive_timeout(Duration::from_secs(10))
            .keep_alive_while_idle(true);
        let channel = if on_socket {
            endpoint.connect_lazy()
        } else {
            endpoint.connect().await?
        };
        Ok(Self {
            client: FsalServiceClient::new(channel),
        })
    }

    /// Create from an existing channel.
    pub fn from_channel(channel: Channel) -> Self {
        Self {
            client: FsalServiceClient::new(channel),
        }
    }
}

/// Convert domain FsalAccessPolicy to proto FsalAccessPolicy.
fn policy_to_proto(policy: &FsalAccessPolicy) -> Option<ProtoPolicy> {
    Some(ProtoPolicy {
        read_paths: policy.read.clone(),
        write_paths: policy.write.clone(),
    })
}

/// Parse a file type string from proto to domain FileType.
fn parse_file_type(s: &str) -> FileType {
    match s {
        "directory" => FileType::Directory,
        "symlink" => FileType::Symlink,
        _ => FileType::File,
    }
}

/// Map a gRPC status to an FsalError: NOT_FOUND, the orchestrator's answer
/// for a path the volume does not hold, is a missing file; every other status
/// is a failed storage call, never a missing file.
fn grpc_to_fsal_error(status: tonic::Status) -> FsalError {
    match status.code() {
        tonic::Code::NotFound => {
            FsalError::Storage(StorageError::FileNotFound(status.message().to_string()))
        }
        _ => FsalError::Storage(StorageError::IoError(status.message().to_string())),
    }
}

/// Whether a call failed because the connection to the orchestrator was
/// lost under it (a dropped or reset connection, a keepalive that went
/// unanswered), not because the orchestrator answered it with an error.
/// tonic reports a dropped connection as `Unknown` carrying the transport
/// error as its source, and a keepalive timeout as `Unavailable`. The
/// orchestrator answers `Unavailable` itself for a storage that could not
/// answer at that moment, which is asked again the same way.
fn connection_lost(status: &tonic::Status) -> bool {
    if status.code() == tonic::Code::Unavailable {
        return true;
    }
    let mut source = std::error::Error::source(status);
    while let Some(error) = source {
        if error.is::<tonic::transport::Error>() {
            return true;
        }
        source = error.source();
    }
    false
}

/// Map a refused `SetMode` to an FsalError: PERMISSION_DENIED, the
/// orchestrator's answer for a mode a volume file does not keep, is a
/// refusal the mount answers EPERM; any other status maps as every call's.
fn set_mode_refusal(status: tonic::Status) -> FsalError {
    match status.code() {
        tonic::Code::PermissionDenied => {
            FsalError::Storage(StorageError::PermissionDenied(status.message().to_string()))
        }
        _ => grpc_to_fsal_error(status),
    }
}

/// Map a refused `DeleteDirectory` to an FsalError: FAILED_PRECONDITION, the
/// orchestrator's answer for a directory that is not empty, is a refusal the
/// mount answers ENOTEMPTY; any other status maps as every call's.
fn rmdir_refusal(status: tonic::Status) -> FsalError {
    match status.code() {
        tonic::Code::FailedPrecondition => {
            FsalError::Storage(StorageError::NotEmpty(status.message().to_string()))
        }
        _ => grpc_to_fsal_error(status),
    }
}

/// Map a call timeout to an FsalError.
fn timeout_to_fsal_error(_: tokio::time::error::Elapsed) -> FsalError {
    FsalError::Storage(StorageError::IoError(
        "FSAL gRPC call timed out after 30s".to_string(),
    ))
}

/// The answer to the call `ask` sends, a call that changes nothing. One lost
/// with the connection to the orchestrator under it is sent again (ITEM-566:
/// a step's `cp` of its tree got "Input/output error" for files that were
/// there), each time as a call of its own, to which `ask` gives its own
/// request_id; the channel reconnects for it. An error the orchestrator
/// answered is final at once.
async fn asked_again<T, F, Fut>(call: &'static str, path: &str, ask: F) -> Result<T, FsalError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
{
    let mut wait = READ_FIRST_WAIT;
    let mut tries = 1;
    loop {
        let status = match tokio::time::timeout(GRPC_CALL_TIMEOUT, ask()).await {
            Err(elapsed) => return Err(timeout_to_fsal_error(elapsed)),
            Ok(Ok(answer)) => return Ok(answer.into_inner()),
            Ok(Err(status)) => status,
        };
        if tries == READ_TRIES || !connection_lost(&status) {
            return Err(grpc_to_fsal_error(status));
        }
        tracing::warn!(
            call,
            %path,
            tries,
            error = %status,
            "the connection to the orchestrator was lost under a read; it is asked again"
        );
        tokio::time::sleep(wait).await;
        wait *= 4;
        tries += 1;
    }
}

/// A fresh id for one FSAL call (zaru ITEM-1462). It is inside the message
/// the call's SEAL envelope signs, so two otherwise identical calls (the
/// same Getattr of the same path, twice in a second) have different replay
/// keys (ADR-167 D2 check 4: the token's `jti` plus the digest of the signed
/// message), and neither is refused as a replay of the other.
fn request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Convert an optional workflow execution UUID to the proto string field.
/// Empty string signals "not set" (proto3 default).
fn wf_id_to_proto(wf_id: Option<uuid::Uuid>) -> String {
    wf_id.map(|id| id.to_string()).unwrap_or_default()
}

#[async_trait]
impl FsalBackend for GrpcFsalBackend {
    async fn getattr(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        uid: u32,
        gid: u32,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<FileAttributes, FsalError> {
        let resp = asked_again("getattr", path, || {
            let mut client = self.client.clone();
            let request = FsalGetattrRequest {
                execution_id: execution_id.0.to_string(),
                volume_id: volume_id.0.to_string(),
                path: path.to_string(),
                container_uid: uid,
                container_gid: gid,
                workflow_execution_id: wf_id_to_proto(workflow_execution_id),
                request_id: request_id(),
            };
            async move { client.getattr(request).await }
        })
        .await?;

        Ok(FileAttributes {
            file_type: parse_file_type(&resp.file_type),
            size: resp.size,
            mtime: resp.mtime,
            atime: resp.atime,
            ctime: resp.ctime,
            mode: resp.mode,
            uid,
            gid,
            nlink: resp.nlink,
        })
    }

    async fn lookup(
        &self,
        handle: &AegisFileHandle,
        parent_path: &str,
        name: &str,
    ) -> Result<AegisFileHandle, FsalError> {
        let resp = asked_again("lookup", name, || {
            let mut client = self.client.clone();
            let request = FsalLookupRequest {
                execution_id: handle
                    .execution_id()
                    .map(|id| id.0.to_string())
                    .unwrap_or_default(),
                volume_id: handle.volume_id.0.to_string(),
                parent_path: parent_path.to_string(),
                name: name.to_string(),
                workflow_execution_id: wf_id_to_proto(handle.workflow_execution_id()),
                request_id: request_id(),
            };
            async move { client.lookup(request).await }
        })
        .await?;

        AegisFileHandle::from_bytes(&resp.file_handle)
    }

    async fn readdir(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        policy: &FsalAccessPolicy,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Vec<DirEntry>, FsalError> {
        let resp = asked_again("readdir", path, || {
            let mut client = self.client.clone();
            let request = FsalReaddirRequest {
                execution_id: execution_id.0.to_string(),
                volume_id: volume_id.0.to_string(),
                path: path.to_string(),
                policy: policy_to_proto(policy),
                workflow_execution_id: wf_id_to_proto(workflow_execution_id),
                request_id: request_id(),
            };
            async move { client.readdir(request).await }
        })
        .await?;

        Ok(resp
            .entries
            .into_iter()
            .map(|e| DirEntry {
                name: e.name,
                file_type: parse_file_type(&e.file_type),
            })
            .collect())
    }

    async fn read(
        &self,
        handle: &AegisFileHandle,
        path: &str,
        policy: &FsalAccessPolicy,
        offset: u64,
        size: usize,
    ) -> Result<Vec<u8>, FsalError> {
        let resp = asked_again("read", path, || {
            let mut client = self.client.clone();
            let request = FsalReadRequest {
                execution_id: handle
                    .execution_id()
                    .map(|id| id.0.to_string())
                    .unwrap_or_default(),
                volume_id: handle.volume_id.0.to_string(),
                path: path.to_string(),
                policy: policy_to_proto(policy),
                offset,
                size: size as u32,
                workflow_execution_id: wf_id_to_proto(handle.workflow_execution_id()),
                request_id: request_id(),
            };
            async move { client.read(request).await }
        })
        .await?;

        Ok(resp.data)
    }

    async fn write(
        &self,
        handle: &AegisFileHandle,
        path: &str,
        policy: &FsalAccessPolicy,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, FsalError> {
        let request = FsalWriteRequest {
            execution_id: handle
                .execution_id()
                .map(|id| id.0.to_string())
                .unwrap_or_default(),
            volume_id: handle.volume_id.0.to_string(),
            path: path.to_string(),
            policy: policy_to_proto(policy),
            offset,
            data: data.to_vec(),
            workflow_execution_id: wf_id_to_proto(handle.workflow_execution_id()),
            // Set per attempt below.
            request_id: String::new(),
        };

        // A write lost with the connection under it (`storage-faults` (a),
        // 2026-12-12: `FUSE write failed error=… transport error`, then git's
        // `fatal: write error`) is sent once more, at the same offset with
        // the same bytes: a write by offset lands the same bytes in the same
        // place however often it is made. The channel reconnects for it.
        let mut retried = false;
        let resp = loop {
            let sent = tokio::time::timeout(
                GRPC_CALL_TIMEOUT,
                // Each attempt is a call of its own with its own request_id:
                // the same envelope sent again is a replay, which the
                // orchestrator refuses (ADR-167 D2 check 4).
                self.client.clone().write(FsalWriteRequest {
                    request_id: request_id(),
                    ..request.clone()
                }),
            )
            .await
            .map_err(timeout_to_fsal_error)?;
            match sent {
                Ok(resp) => break resp.into_inner(),
                Err(status) if !retried && connection_lost(&status) => {
                    tracing::warn!(
                        %path,
                        offset,
                        error = %status,
                        "the connection to the orchestrator was lost under a write; it is sent again"
                    );
                    retried = true;
                }
                Err(status) => return Err(grpc_to_fsal_error(status)),
            }
        };

        Ok(resp.bytes_written as usize)
    }

    async fn truncate(
        &self,
        handle: &AegisFileHandle,
        path: &str,
        policy: &FsalAccessPolicy,
        size: u64,
    ) -> Result<(), FsalError> {
        tokio::time::timeout(
            GRPC_CALL_TIMEOUT,
            self.client.clone().truncate(FsalTruncateRequest {
                execution_id: handle
                    .execution_id()
                    .map(|id| id.0.to_string())
                    .unwrap_or_default(),
                volume_id: handle.volume_id.0.to_string(),
                path: path.to_string(),
                policy: policy_to_proto(policy),
                size,
                workflow_execution_id: wf_id_to_proto(handle.workflow_execution_id()),
                request_id: request_id(),
            }),
        )
        .await
        .map_err(timeout_to_fsal_error)?
        .map_err(grpc_to_fsal_error)?;

        Ok(())
    }

    async fn set_mode(
        &self,
        handle: &AegisFileHandle,
        path: &str,
        policy: &FsalAccessPolicy,
        mode: u32,
    ) -> Result<(), FsalError> {
        tokio::time::timeout(
            GRPC_CALL_TIMEOUT,
            self.client.clone().set_mode(FsalSetModeRequest {
                execution_id: handle
                    .execution_id()
                    .map(|id| id.0.to_string())
                    .unwrap_or_default(),
                volume_id: handle.volume_id.0.to_string(),
                path: path.to_string(),
                policy: policy_to_proto(policy),
                mode,
                workflow_execution_id: wf_id_to_proto(handle.workflow_execution_id()),
                request_id: request_id(),
            }),
        )
        .await
        .map_err(timeout_to_fsal_error)?
        .map_err(set_mode_refusal)?;

        Ok(())
    }

    async fn create_file(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        mode: u32,
        policy: &FsalAccessPolicy,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<AegisFileHandle, FsalError> {
        let resp = tokio::time::timeout(
            GRPC_CALL_TIMEOUT,
            self.client.clone().create_file(ProtoCreateFile {
                execution_id: execution_id.0.to_string(),
                volume_id: volume_id.0.to_string(),
                path: path.to_string(),
                policy: policy_to_proto(policy),
                workflow_execution_id: wf_id_to_proto(workflow_execution_id),
                mode,
                request_id: request_id(),
            }),
        )
        .await
        .map_err(timeout_to_fsal_error)?
        .map_err(grpc_to_fsal_error)?
        .into_inner();

        AegisFileHandle::from_bytes(&resp.file_handle)
    }

    async fn create_directory(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        policy: &FsalAccessPolicy,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<(), FsalError> {
        tokio::time::timeout(
            GRPC_CALL_TIMEOUT,
            self.client.clone().create_directory(FsalMutateRequest {
                execution_id: execution_id.0.to_string(),
                volume_id: volume_id.0.to_string(),
                path: path.to_string(),
                policy: policy_to_proto(policy),
                workflow_execution_id: wf_id_to_proto(workflow_execution_id),
                request_id: request_id(),
            }),
        )
        .await
        .map_err(timeout_to_fsal_error)?
        .map_err(grpc_to_fsal_error)?;
        Ok(())
    }

    async fn delete_file(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        policy: &FsalAccessPolicy,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<(), FsalError> {
        tokio::time::timeout(
            GRPC_CALL_TIMEOUT,
            self.client.clone().delete_file(FsalMutateRequest {
                execution_id: execution_id.0.to_string(),
                volume_id: volume_id.0.to_string(),
                path: path.to_string(),
                policy: policy_to_proto(policy),
                workflow_execution_id: wf_id_to_proto(workflow_execution_id),
                request_id: request_id(),
            }),
        )
        .await
        .map_err(timeout_to_fsal_error)?
        .map_err(grpc_to_fsal_error)?;
        Ok(())
    }

    async fn delete_directory(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        policy: &FsalAccessPolicy,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<(), FsalError> {
        tokio::time::timeout(
            GRPC_CALL_TIMEOUT,
            self.client.clone().delete_directory(FsalMutateRequest {
                execution_id: execution_id.0.to_string(),
                volume_id: volume_id.0.to_string(),
                path: path.to_string(),
                policy: policy_to_proto(policy),
                workflow_execution_id: wf_id_to_proto(workflow_execution_id),
                request_id: request_id(),
            }),
        )
        .await
        .map_err(timeout_to_fsal_error)?
        .map_err(rmdir_refusal)?;
        Ok(())
    }

    async fn rename(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        from_path: &str,
        to_path: &str,
        policy: &FsalAccessPolicy,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<(), FsalError> {
        tokio::time::timeout(
            GRPC_CALL_TIMEOUT,
            self.client.clone().rename(FsalRenameRequest {
                execution_id: execution_id.0.to_string(),
                volume_id: volume_id.0.to_string(),
                from_path: from_path.to_string(),
                to_path: to_path.to_string(),
                policy: policy_to_proto(policy),
                workflow_execution_id: wf_id_to_proto(workflow_execution_id),
                request_id: request_id(),
            }),
        )
        .await
        .map_err(timeout_to_fsal_error)?
        .map_err(grpc_to_fsal_error)?;
        Ok(())
    }

    async fn sync(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<(), FsalError> {
        tokio::time::timeout(
            GRPC_CALL_TIMEOUT,
            self.client.clone().sync(FsalSyncRequest {
                execution_id: execution_id.0.to_string(),
                volume_id: volume_id.0.to_string(),
                workflow_execution_id: wf_id_to_proto(workflow_execution_id),
                request_id: request_id(),
            }),
        )
        .await
        .map_err(timeout_to_fsal_error)?
        .map_err(grpc_to_fsal_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::aegis_runtime_proto::fsal_service_server::{
        FsalService, FsalServiceServer,
    };
    use crate::infrastructure::aegis_runtime_proto::{
        FsalCreateFileResponse, FsalGetattrResponse, FsalLookupResponse, FsalMutateResponse,
        FsalReadResponse, FsalReaddirResponse, FsalWriteResponse,
    };
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tonic::{Request, Response, Status};

    /// An orchestrator that answers every write, create and chmod, and
    /// keeps what it was sent.
    #[derive(Default)]
    struct Recording {
        writes: parking_lot::Mutex<Vec<(u64, Vec<u8>)>>,
        creates: parking_lot::Mutex<Vec<(String, u32)>>,
        modes: parking_lot::Mutex<Vec<(String, u32)>>,
        /// Every call that changes nothing and reached it: its name and
        /// what it asked for.
        asked: parking_lot::Mutex<Vec<String>>,
    }

    /// The path whose read the recording orchestrator answers with an error.
    const REFUSED: &str = "/src/refused.rs";

    /// The path whose first read the recording orchestrator answers as one
    /// its storage could not answer at that moment, and whose next it serves.
    const FOR_A_MOMENT: &str = "/src/for-a-moment.rs";

    /// The service the test serves, sharing its recording with the test.
    struct Recorder(Arc<Recording>);

    #[tonic::async_trait]
    impl FsalService for Recorder {
        async fn getattr(
            &self,
            request: Request<FsalGetattrRequest>,
        ) -> Result<Response<FsalGetattrResponse>, Status> {
            let path = request.into_inner().path;
            self.0.asked.lock().push(format!("getattr {path}"));
            Ok(Response::new(FsalGetattrResponse {
                size: 5,
                file_type: "file".to_string(),
                ..Default::default()
            }))
        }
        async fn lookup(
            &self,
            request: Request<FsalLookupRequest>,
        ) -> Result<Response<FsalLookupResponse>, Status> {
            let name = request.into_inner().name;
            self.0.asked.lock().push(format!("lookup {name}"));
            let path = format!("/src/{name}");
            let handle = AegisFileHandle::new(ExecutionId::new(), VolumeId::new(), &path);
            Ok(Response::new(FsalLookupResponse {
                file_handle: handle.to_bytes().unwrap(),
            }))
        }
        async fn readdir(
            &self,
            request: Request<FsalReaddirRequest>,
        ) -> Result<Response<FsalReaddirResponse>, Status> {
            let path = request.into_inner().path;
            self.0.asked.lock().push(format!("readdir {path}"));
            let entry = crate::infrastructure::aegis_runtime_proto::FsalDirEntry {
                name: "a.rs".to_string(),
                file_type: "file".to_string(),
            };
            Ok(Response::new(FsalReaddirResponse {
                entries: vec![entry],
            }))
        }
        async fn read(
            &self,
            request: Request<FsalReadRequest>,
        ) -> Result<Response<FsalReadResponse>, Status> {
            let path = request.into_inner().path;
            let asked = format!("read {path}");
            let first = !self.0.asked.lock().contains(&asked);
            self.0.asked.lock().push(asked);
            if path == FOR_A_MOMENT && first {
                return Err(Status::unavailable(
                    "the volume's lease could not be confirmed",
                ));
            }
            if path == REFUSED {
                return Err(Status::internal("the filer did not answer"));
            }
            Ok(Response::new(FsalReadResponse {
                data: b"bytes".to_vec(),
            }))
        }
        async fn write(
            &self,
            request: Request<FsalWriteRequest>,
        ) -> Result<Response<FsalWriteResponse>, Status> {
            let request = request.into_inner();
            let written = request.data.len() as u32;
            self.0.writes.lock().push((request.offset, request.data));
            Ok(Response::new(FsalWriteResponse {
                bytes_written: written,
            }))
        }
        async fn create_file(
            &self,
            request: Request<ProtoCreateFile>,
        ) -> Result<Response<FsalCreateFileResponse>, Status> {
            let request = request.into_inner();
            let handle = AegisFileHandle::new(ExecutionId::new(), VolumeId::new(), &request.path);
            self.0.creates.lock().push((request.path, request.mode));
            Ok(Response::new(FsalCreateFileResponse {
                file_handle: handle.to_bytes().unwrap(),
            }))
        }
        async fn create_directory(
            &self,
            _: Request<FsalMutateRequest>,
        ) -> Result<Response<FsalMutateResponse>, Status> {
            Err(Status::unimplemented("create_directory"))
        }
        async fn delete_file(
            &self,
            _: Request<FsalMutateRequest>,
        ) -> Result<Response<FsalMutateResponse>, Status> {
            Err(Status::unimplemented("delete_file"))
        }
        async fn delete_directory(
            &self,
            _: Request<FsalMutateRequest>,
        ) -> Result<Response<FsalMutateResponse>, Status> {
            Err(Status::unimplemented("delete_directory"))
        }
        async fn rename(
            &self,
            _: Request<FsalRenameRequest>,
        ) -> Result<Response<FsalMutateResponse>, Status> {
            Err(Status::unimplemented("rename"))
        }
        async fn truncate(
            &self,
            _: Request<FsalTruncateRequest>,
        ) -> Result<Response<FsalMutateResponse>, Status> {
            Err(Status::unimplemented("truncate"))
        }
        async fn set_mode(
            &self,
            request: Request<FsalSetModeRequest>,
        ) -> Result<Response<FsalMutateResponse>, Status> {
            let request = request.into_inner();
            self.0.modes.lock().push((request.path, request.mode));
            match request.mode {
                0o755 | 0o644 => Ok(Response::new(FsalMutateResponse {})),
                _ => Err(Status::permission_denied("a volume keeps 0755 and 0644")),
            }
        }
        async fn sync(
            &self,
            _: Request<crate::infrastructure::aegis_runtime_proto::FsalSyncRequest>,
        ) -> Result<Response<FsalMutateResponse>, Status> {
            Err(Status::unimplemented("sync"))
        }
    }

    /// A TCP proxy to `upstream` that, the first time it sees `marker` in
    /// what the client sends, drops that connection there, mid-write, and
    /// forwards everything else.
    async fn proxy_dropping_once(
        upstream: std::net::SocketAddr,
        marker: &'static [u8],
    ) -> std::net::SocketAddr {
        proxy_dropping(upstream, marker, 1).await
    }

    /// A TCP proxy to `upstream` that, the first `times` times it sees
    /// `marker` in what the client sends, drops that connection there, the
    /// call unsent, and forwards everything else.
    async fn proxy_dropping(
        upstream: std::net::SocketAddr,
        marker: &'static [u8],
        times: usize,
    ) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let left = Arc::new(parking_lot::Mutex::new(times));
        tokio::spawn(async move {
            loop {
                let (client, _) = listener.accept().await.unwrap();
                let server = TcpStream::connect(upstream).await.unwrap();
                let left = left.clone();
                tokio::spawn(async move {
                    let (mut client_read, mut client_write) = client.into_split();
                    let (mut server_read, mut server_write) = server.into_split();
                    let upward = async move {
                        let mut buffer = vec![0u8; 64 * 1024];
                        loop {
                            let n = match client_read.read(&mut buffer).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => n,
                            };
                            let seen = buffer[..n].windows(marker.len()).any(|w| w == marker);
                            if seen {
                                let mut left = left.lock();
                                if *left > 0 {
                                    *left -= 1;
                                    return; // drop the connection, the call unsent
                                }
                            }
                            if server_write.write_all(&buffer[..n]).await.is_err() {
                                return;
                            }
                        }
                    };
                    let downward = async move {
                        let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
                    };
                    // Either direction ending ends the connection both ways.
                    tokio::select! {
                        _ = upward => {}
                        _ = downward => {}
                    }
                });
            }
        });
        address
    }

    /// `storage-faults` (a): the connection to the orchestrator dropped
    /// under a write of a clone's pack, and the write failed the clone. The
    /// write is sent once more, at the same offset with the same bytes, on a
    /// new connection.
    #[tokio::test]
    async fn a_write_lost_with_its_connection_is_sent_once_more_at_the_same_offset() {
        let recording = Arc::new(Recording::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = listener.local_addr().unwrap();
        let service = FsalServiceServer::new(Recorder(recording.clone()));
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let proxy = proxy_dropping_once(upstream, b"PACK-BYTES-AT-4096").await;

        let backend = GrpcFsalBackend::connect(&format!("http://{proxy}"))
            .await
            .unwrap();
        let handle = AegisFileHandle::new(ExecutionId::new(), VolumeId::new(), "/pack");
        let written = backend
            .write(
                &handle,
                "/pack",
                &FsalAccessPolicy::default(),
                4096,
                b"PACK-BYTES-AT-4096",
            )
            .await;

        assert_eq!(written.map_err(|e| e.to_string()), Ok(18));
        assert_eq!(
            recording.writes.lock().clone(),
            vec![(4096, b"PACK-BYTES-AT-4096".to_vec())],
            "the orchestrator did not receive the write once, at its offset"
        );
    }

    /// A backend whose connection to an orchestrator that answers is dropped
    /// the first `times` times it sends `marker`, with what that orchestrator
    /// was asked.
    async fn backend_dropping(
        marker: &'static [u8],
        times: usize,
    ) -> (GrpcFsalBackend, Arc<Recording>) {
        let recording = Arc::new(Recording::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = listener.local_addr().unwrap();
        let service = FsalServiceServer::new(Recorder(recording.clone()));
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let proxy = proxy_dropping(upstream, marker, times).await;
        let backend = GrpcFsalBackend::connect(&format!("http://{proxy}"))
            .await
            .unwrap();
        (backend, recording)
    }

    /// ITEM-566: a step's `cp` of its tree got "Input/output error" for a
    /// file that was there. A read changes nothing, so one lost with the
    /// connection to the orchestrator under it is asked again, and reaches
    /// the orchestrator once.
    #[tokio::test]
    async fn a_read_lost_with_its_connection_is_asked_again() {
        let (backend, recording) = backend_dropping(b"/src/read-lost-once.rs", 1).await;
        let path = "/src/read-lost-once.rs";
        let handle = AegisFileHandle::new(ExecutionId::new(), VolumeId::new(), path);
        let read = backend
            .read(&handle, path, &FsalAccessPolicy::default(), 0, 5)
            .await;

        assert_eq!(read.map_err(|e| e.to_string()), Ok(b"bytes".to_vec()));
        let asked = recording.asked.lock().clone();
        assert_eq!(asked, [format!("read {path}")]);
    }

    /// ITEM-566: the same `cp` got "cannot stat" for a file that was there.
    #[tokio::test]
    async fn a_stat_lost_with_its_connection_is_asked_again() {
        let (backend, recording) = backend_dropping(b"/src/stat-lost-once.rs", 1).await;
        let path = "/src/stat-lost-once.rs";
        let stat = backend
            .getattr(ExecutionId::new(), VolumeId::new(), path, 1000, 1000, None)
            .await;

        assert_eq!(stat.map(|a| a.size).map_err(|e| e.to_string()), Ok(5));
        let asked = recording.asked.lock().clone();
        assert_eq!(asked, [format!("getattr {path}")]);
    }

    /// A stat through the mount is a lookup and then a getattr: the lookup
    /// is asked again as well.
    #[tokio::test]
    async fn a_lookup_lost_with_its_connection_is_asked_again() {
        let (backend, recording) = backend_dropping(b"looked-up.rs", 1).await;
        let parent = AegisFileHandle::new(ExecutionId::new(), VolumeId::new(), "/src");
        let found = backend.lookup(&parent, "/src", "looked-up.rs").await;

        assert_eq!(found.map(|_| ()).map_err(|e| e.to_string()), Ok(()));
        let asked = recording.asked.lock().clone();
        assert_eq!(asked, ["lookup looked-up.rs"]);
    }

    /// A listing changes nothing either.
    #[tokio::test]
    async fn a_listing_lost_with_its_connection_is_asked_again() {
        let (backend, recording) = backend_dropping(b"/src/listed-once", 1).await;
        let path = "/src/listed-once";
        let policy = FsalAccessPolicy::default();
        let listed = backend
            .readdir(ExecutionId::new(), VolumeId::new(), path, &policy, None)
            .await;

        let entries = listed.map(|entries| entries.len());
        assert_eq!(entries.map_err(|e| e.to_string()), Ok(1));
        let asked = recording.asked.lock().clone();
        assert_eq!(asked, [format!("readdir {path}")]);
    }

    /// A read whose connection is lost every time ends with an error after
    /// a few tries, and none of them reached the orchestrator.
    #[tokio::test]
    async fn a_read_lost_every_time_is_not_asked_without_end() {
        let (backend, recording) = backend_dropping(b"/src/lost.rs", usize::MAX).await;
        let path = "/src/lost.rs";
        let handle = AegisFileHandle::new(ExecutionId::new(), VolumeId::new(), path);
        let read = backend
            .read(&handle, path, &FsalAccessPolicy::default(), 0, 5)
            .await;

        assert!(read.is_err(), "a read nobody answered gave bytes");
        assert!(recording.asked.lock().is_empty());
    }

    /// An error the orchestrator answered is final: the read is sent once.
    #[tokio::test]
    async fn a_read_the_orchestrator_refused_is_not_asked_again() {
        let (backend, recording) = backend_dropping(b"never sent", 0).await;
        let path = REFUSED;
        let handle = AegisFileHandle::new(ExecutionId::new(), VolumeId::new(), path);
        let read = backend
            .read(&handle, path, &FsalAccessPolicy::default(), 0, 5)
            .await;

        assert!(read.is_err(), "a read the orchestrator refused gave bytes");
        let asked = recording.asked.lock().clone();
        assert_eq!(asked, [format!("read {path}")]);
    }

    /// ITEM-566: the orchestrator answers a read UNAVAILABLE when its storage
    /// could not answer at that moment. The read is asked again, and gives
    /// the file once the storage answers.
    #[tokio::test]
    async fn a_read_the_orchestrator_could_not_answer_for_a_moment_gives_the_file() {
        let (backend, recording) = backend_dropping(b"never sent", 0).await;
        let path = FOR_A_MOMENT;
        let handle = AegisFileHandle::new(ExecutionId::new(), VolumeId::new(), path);
        let read = backend
            .read(&handle, path, &FsalAccessPolicy::default(), 0, 5)
            .await;

        assert_eq!(read.map_err(|e| e.to_string()), Ok(b"bytes".to_vec()));
        let asked = recording.asked.lock().clone();
        assert_eq!(asked, [format!("read {path}"), format!("read {path}")]);
    }

    /// ITEM-1418: the mount's create carries the mode it asks for, and its
    /// chmod reaches the orchestrator as `SetMode`; a mode the orchestrator
    /// refuses is a refusal the mount answers EPERM, not an I/O error
    /// (ADR-036 Update `file-modes-2026-12-22`, M5).
    #[tokio::test]
    async fn a_creates_mode_and_a_chmod_reach_the_orchestrator() {
        let recording = Arc::new(Recording::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = FsalServiceServer::new(Recorder(recording.clone()));
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let backend = GrpcFsalBackend::connect(&format!("http://{address}"))
            .await
            .unwrap();
        let policy = FsalAccessPolicy::default();
        let path = "/run.sh";

        let handle = backend
            .create_file(
                ExecutionId::new(),
                VolumeId::new(),
                "/run.sh",
                0o755,
                &policy,
                None,
            )
            .await
            .unwrap();
        backend
            .set_mode(&handle, path, &policy, 0o644)
            .await
            .expect("chmod 644");
        let refused = backend.set_mode(&handle, path, &policy, 0o700).await;

        assert_eq!(
            recording.creates.lock().clone(),
            vec![(path.to_string(), 0o755)]
        );
        assert_eq!(
            recording.modes.lock().clone(),
            vec![(path.to_string(), 0o644), (path.to_string(), 0o700)]
        );
        assert!(
            matches!(
                refused,
                Err(FsalError::Storage(StorageError::PermissionDenied(_)))
            ),
            "got {refused:?}"
        );
    }

    /// The most a mount passes on in one write, its gathered bytes at the
    /// threshold and one more kernel write, reaches the orchestrator in one
    /// message: the service is built as the orchestrator builds it.
    #[tokio::test]
    async fn the_largest_write_a_mount_passes_on_reaches_the_orchestrator() {
        let recording = Arc::new(Recording::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = FsalServiceServer::new(Recorder(recording.clone()));
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let backend = GrpcFsalBackend::connect(&format!("http://{address}"))
            .await
            .unwrap();
        let handle = AegisFileHandle::new(ExecutionId::new(), VolumeId::new(), "/big");
        let largest = vec![7u8; super::super::write_buffer::WRITE_BUFFER_FLUSH_AT + 128 * 1024];
        let written = backend
            .write(&handle, "/big", &FsalAccessPolicy::default(), 0, &largest)
            .await;
        assert_eq!(written.map_err(|e| e.to_string()), Ok(largest.len()));
        assert_eq!(recording.writes.lock().len(), 1);
    }

    /// An error the orchestrator answers is not a lost connection: it is
    /// reported, not sent again.
    #[test]
    fn an_answered_error_is_not_a_lost_connection() {
        assert!(!connection_lost(&Status::permission_denied("no")));
        assert!(!connection_lost(&Status::unknown("the storage refused it")));
        assert!(connection_lost(&Status::unavailable("keepalive")));
    }

    /// ITEM-646: FAILED_PRECONDITION is the orchestrator's answer to an rmdir
    /// of a directory that is not empty; any other status is what it is for
    /// every call.
    #[test]
    fn a_refused_rmdir_is_a_directory_that_is_not_empty() {
        assert!(matches!(
            rmdir_refusal(Status::failed_precondition("/d")),
            FsalError::Storage(StorageError::NotEmpty(_))
        ));
        assert!(matches!(
            rmdir_refusal(Status::not_found("/d")),
            FsalError::Storage(StorageError::FileNotFound(_))
        ));
        assert!(matches!(
            rmdir_refusal(Status::internal("the filer did not answer")),
            FsalError::Storage(StorageError::IoError(_))
        ));
    }

    /// The orchestrator answers a path the volume does not hold as NOT_FOUND;
    /// the mount must hear it as a missing file, and every other refusal or
    /// failure as what it is, never as a missing file.
    #[test]
    fn not_found_is_a_missing_file_and_nothing_else_is() {
        assert!(matches!(
            grpc_to_fsal_error(Status::not_found("/repo/absent")),
            FsalError::Storage(StorageError::FileNotFound(_))
        ));
        for status in [
            Status::internal("the filer did not answer"),
            Status::unknown("reset"),
            Status::permission_denied("no"),
        ] {
            assert!(
                !matches!(
                    grpc_to_fsal_error(status.clone()),
                    FsalError::Storage(StorageError::FileNotFound(_))
                        | FsalError::Storage(StorageError::NotFound(_))
                ),
                "{status:?} was heard as a missing file"
            );
        }
    }
}
