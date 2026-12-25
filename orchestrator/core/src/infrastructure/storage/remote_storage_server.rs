// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Remote Storage gRPC Server (ADR-064)
//!
//! Remote storage between nodes is not built. A node refuses every call of
//! `RemoteStorageService` with one sentence that says so, whoever calls and
//! whatever the call carries. The handler holds no file layer, volume or
//! cluster state, so no call reaches storage.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Server-side refusal of cross-node volume operations

use tonic::{Request, Response, Status};

use crate::infrastructure::aegis_remote_storage_proto::{
    remote_storage_service_server::RemoteStorageService, CloseFileRequest, CreateFileRequest,
    GetUsageRequest, GetUsageResponse, HealthCheckRequest, OpenFileRequest, OpenFileResponse,
    ReadAtRequest, ReadAtResponse, ReaddirResponse, RemoteStorageRequest, RemoteStorageResponse,
    RenameRequest, SetModeRequest, SetQuotaRequest, StatResponse, WriteAtRequest, WriteAtResponse,
};

/// gRPC handler for `RemoteStorageService`: every RPC is refused.
pub struct RemoteStorageServiceHandler;

/// The refusal every RPC answers.
fn not_built() -> Status {
    Status::unimplemented("Remote storage between nodes is not built.")
}

#[tonic::async_trait]
impl RemoteStorageService for RemoteStorageServiceHandler {
    async fn create_directory(
        &self,
        _: Request<RemoteStorageRequest>,
    ) -> Result<Response<RemoteStorageResponse>, Status> {
        Err(not_built())
    }

    async fn delete_directory(
        &self,
        _: Request<RemoteStorageRequest>,
    ) -> Result<Response<RemoteStorageResponse>, Status> {
        Err(not_built())
    }

    async fn set_quota(
        &self,
        _: Request<SetQuotaRequest>,
    ) -> Result<Response<RemoteStorageResponse>, Status> {
        Err(not_built())
    }

    async fn get_usage(
        &self,
        _: Request<GetUsageRequest>,
    ) -> Result<Response<GetUsageResponse>, Status> {
        Err(not_built())
    }

    async fn open_file(
        &self,
        _: Request<OpenFileRequest>,
    ) -> Result<Response<OpenFileResponse>, Status> {
        Err(not_built())
    }

    async fn read_at(&self, _: Request<ReadAtRequest>) -> Result<Response<ReadAtResponse>, Status> {
        Err(not_built())
    }

    async fn write_at(
        &self,
        _: Request<WriteAtRequest>,
    ) -> Result<Response<WriteAtResponse>, Status> {
        Err(not_built())
    }

    async fn close_file(
        &self,
        _: Request<CloseFileRequest>,
    ) -> Result<Response<RemoteStorageResponse>, Status> {
        Err(not_built())
    }

    async fn stat(
        &self,
        _: Request<RemoteStorageRequest>,
    ) -> Result<Response<StatResponse>, Status> {
        Err(not_built())
    }

    async fn readdir(
        &self,
        _: Request<RemoteStorageRequest>,
    ) -> Result<Response<ReaddirResponse>, Status> {
        Err(not_built())
    }

    async fn create_file(
        &self,
        _: Request<CreateFileRequest>,
    ) -> Result<Response<OpenFileResponse>, Status> {
        Err(not_built())
    }

    async fn delete_file(
        &self,
        _: Request<RemoteStorageRequest>,
    ) -> Result<Response<RemoteStorageResponse>, Status> {
        Err(not_built())
    }

    async fn rename(
        &self,
        _: Request<RenameRequest>,
    ) -> Result<Response<RemoteStorageResponse>, Status> {
        Err(not_built())
    }

    async fn set_mode(
        &self,
        _: Request<SetModeRequest>,
    ) -> Result<Response<RemoteStorageResponse>, Status> {
        Err(not_built())
    }

    async fn health_check(
        &self,
        _: Request<HealthCheckRequest>,
    ) -> Result<Response<RemoteStorageResponse>, Status> {
        Err(not_built())
    }
}
