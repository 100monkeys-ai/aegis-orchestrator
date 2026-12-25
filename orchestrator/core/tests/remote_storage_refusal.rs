// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Remote storage between nodes is not built (AEGIS ADR-064): a node refuses
//! every call of `RemoteStorageService`, and its handler holds no file layer,
//! volume or cluster state a call could reach.

use aegis_orchestrator_core::infrastructure::aegis_remote_storage_proto::{
    remote_storage_service_server::RemoteStorageService, CloseFileRequest, CreateFileRequest,
    GetUsageRequest, HealthCheckRequest, OpenFileRequest, ReadAtRequest, RemoteStorageRequest,
    RenameRequest, SetModeRequest, SetQuotaRequest, WriteAtRequest,
};
use aegis_orchestrator_core::infrastructure::storage::RemoteStorageServiceHandler;
use tonic::{Code, Request};

fn volume() -> String {
    "7b0f5a52-3c1e-4f0e-9c55-0d8f3f1f2a10".to_string()
}

fn path() -> String {
    "/workspace/notes.txt".to_string()
}

fn at_path() -> Request<RemoteStorageRequest> {
    Request::new(RemoteStorageRequest {
        envelope: None,
        volume_id: volume(),
        path: path(),
    })
}

/// Every RPC the service defines, those that name an open file by its handle
/// and the quota, usage and health calls included, is refused with the same
/// plain sentence.
#[tokio::test]
async fn every_remote_storage_call_is_refused_as_not_built() {
    // The handler takes nothing: there is no storage behind it.
    let host = RemoteStorageServiceHandler;

    let set_quota = Request::new(SetQuotaRequest {
        envelope: None,
        volume_id: volume(),
        path: path(),
        bytes: 1_000,
    });
    let get_usage = Request::new(GetUsageRequest {
        envelope: None,
        volume_id: volume(),
        path: path(),
    });
    let open_file = Request::new(OpenFileRequest {
        envelope: None,
        volume_id: volume(),
        path: path(),
        mode: 0,
    });
    let read_at = Request::new(ReadAtRequest {
        envelope: None,
        volume_id: volume(),
        file_handle: vec![1, 2, 3],
        offset: 0,
        length: 64,
    });
    let write_at = Request::new(WriteAtRequest {
        envelope: None,
        volume_id: volume(),
        file_handle: vec![1, 2, 3],
        offset: 0,
        data: b"hello".to_vec(),
    });
    let close_file = Request::new(CloseFileRequest {
        envelope: None,
        volume_id: volume(),
        file_handle: vec![1, 2, 3],
    });
    let create_file = Request::new(CreateFileRequest {
        envelope: None,
        volume_id: volume(),
        path: path(),
        mode: 0o644,
    });
    let rename = Request::new(RenameRequest {
        envelope: None,
        volume_id: volume(),
        from_path: path(),
        to_path: "/workspace/renamed.txt".to_string(),
    });
    let set_mode = Request::new(SetModeRequest {
        envelope: None,
        volume_id: volume(),
        path: path(),
        mode: 0o755,
    });
    let health_check = Request::new(HealthCheckRequest { envelope: None });

    let answers = [
        (
            "CreateDirectory",
            host.create_directory(at_path()).await.err(),
        ),
        (
            "DeleteDirectory",
            host.delete_directory(at_path()).await.err(),
        ),
        ("SetQuota", host.set_quota(set_quota).await.err()),
        ("GetUsage", host.get_usage(get_usage).await.err()),
        ("OpenFile", host.open_file(open_file).await.err()),
        ("ReadAt", host.read_at(read_at).await.err()),
        ("WriteAt", host.write_at(write_at).await.err()),
        ("CloseFile", host.close_file(close_file).await.err()),
        ("Stat", host.stat(at_path()).await.err()),
        ("Readdir", host.readdir(at_path()).await.err()),
        ("CreateFile", host.create_file(create_file).await.err()),
        ("DeleteFile", host.delete_file(at_path()).await.err()),
        ("Rename", host.rename(rename).await.err()),
        ("SetMode", host.set_mode(set_mode).await.err()),
        ("HealthCheck", host.health_check(health_check).await.err()),
    ];
    assert_eq!(answers.len(), 15, "the service defines fifteen RPCs");

    for (rpc, refused) in answers {
        let refused = refused.unwrap_or_else(|| panic!("{rpc} was served"));
        assert_eq!(refused.code(), Code::Unimplemented, "{rpc}: {refused:?}");
        assert_eq!(
            refused.message(),
            "Remote storage between nodes is not built.",
            "{rpc}"
        );
    }
}
