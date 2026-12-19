// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Build Script for aegis-core
//!
//! This build script compiles Protocol Buffer definitions for gRPC communication
//! with external services, primarily Temporal.io workflow engine integration.
//!
//! # Compilation Targets
//!
//! - **Temporal API**: Workflow service, common types, task queues, history
//!
//! # Code Generation
//!
//! Uses `tonic-build` to generate Rust code from `.proto` files.
//!
//! # Proto File Sources
//!
//! - **Development**: Proto files are read from the workspace `proto/` directory
//! - **CI Publishing**: GitHub Actions copies workspace proto files to `proto-vendor/` before cargo publish
//! - **crates.io**: Published packages include proto-vendor/ directory in the tarball

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Set PROTOC environment variable to point to the vendored protoc binary
    std::env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path().unwrap());

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")?;
    let crate_dir = std::path::Path::new(&manifest_dir);
    let crate_root = crate_dir
        .parent()
        .and_then(|p| p.parent())
        .ok_or("Failed to find crate root")?;

    // Try proto-vendor first (CI/crates.io), fall back to the workspace proto tree.
    let proto_vendor_dir = crate_dir.join("proto-vendor");
    let use_vendor = proto_vendor_dir.exists();

    let (temporal_api_base, include_dirs) = if use_vendor {
        (
            proto_vendor_dir.join("temporal/api"),
            vec![proto_vendor_dir.to_string_lossy().to_string()],
        )
    } else {
        (
            crate_root.join("proto/temporal/api"),
            vec![crate_root.join("proto").to_string_lossy().to_string()],
        )
    };

    let mut protos = Vec::new();

    let temporal_protos = &[
        "workflowservice/v1/service.proto",
        "workflowservice/v1/request_response.proto",
        "common/v1/message.proto",
        "taskqueue/v1/message.proto",
        "enums/v1/workflow.proto",
        "enums/v1/namespace.proto",
        "enums/v1/task_queue.proto",
        "enums/v1/common.proto",
        "enums/v1/query.proto",
        "enums/v1/event_type.proto",
        "enums/v1/failed_cause.proto",
        "enums/v1/reset.proto",
        "enums/v1/schedule.proto",
        "enums/v1/update.proto",
        "enums/v1/batch_operation.proto",
        "enums/v1/deployment.proto",
        "enums/v1/activity.proto",
        "enums/v1/nexus.proto",
        "activity/v1/message.proto",
        "history/v1/message.proto",
        "command/v1/message.proto",
        "protocol/v1/message.proto",
        "rules/v1/message.proto",
        "batch/v1/message.proto",
        "worker/v1/message.proto",
        "sdk/v1/worker_config.proto",
        "sdk/v1/user_metadata.proto",
        "sdk/v1/task_complete_metadata.proto",
        "sdk/v1/workflow_metadata.proto",
        "sdk/v1/enhanced_stack_trace.proto",
        "failure/v1/message.proto",
        "filter/v1/message.proto",
        "namespace/v1/message.proto",
        "query/v1/message.proto",
        "replication/v1/message.proto",
        "schedule/v1/message.proto",
        "update/v1/message.proto",
        "version/v1/message.proto",
        "workflow/v1/message.proto",
        "nexus/v1/message.proto",
        "deployment/v1/message.proto",
    ];
    for proto_file in temporal_protos {
        let full_path = temporal_api_base.join(proto_file);
        if full_path.exists() {
            protos.push(full_path.to_string_lossy().to_string());
        }
    }

    // Only compile if we have proto files to compile
    if !protos.is_empty() {
        tonic_prost_build::configure()
            .build_server(true)
            .build_client(true)
            .compile_protos(&protos, &include_dirs)?;
    }

    // Trigger rebuild if proto files change (development mode)
    if !use_vendor {
        println!(
            "cargo:rerun-if-changed={}",
            crate_root.join("proto/temporal/api").display()
        );
    }

    // ── SeaweedFS filer gRPC (client only) ────────────────────────────────────
    // `proto/seaweedfs/filer.proto` is SeaweedFS 4.55's `weed/pb/filer.proto`
    // (Apache License 2.0, https://github.com/seaweedfs/seaweedfs), vendored
    // unmodified: the storage adapter places a chunk at an offset the filer's
    // HTTP API cannot write at (offset 0 of a longer file) and clips chunks
    // on a truncate, and `UpdateEntry` writes the whole entry back, so every
    // field of `Entry` must be known here or prost would drop it on the way.
    let filer_proto_dir = if use_vendor {
        proto_vendor_dir.join("seaweedfs")
    } else {
        crate_root.join("proto/seaweedfs")
    };
    let filer_proto = filer_proto_dir.join("filer.proto");
    tonic_prost_build::configure()
        .build_server(false)
        .build_client(true)
        .compile_protos(
            &[filer_proto.to_string_lossy().to_string()],
            &[filer_proto_dir.to_string_lossy().to_string()],
        )?;
    println!("cargo:rerun-if-changed={}", filer_proto.display());

    // ── Proto-version assertion (Gap 042-1) ───────────────────────────────────
    // Enforce that the aegis_cortex.proto consumed by the aegis-orchestrator-proto
    // dependency matches the version this crate was written against.
    const EXPECTED_PROTO_VERSION: u32 = 1;
    let cortex_proto_path = crate_dir.join("../../vendor/aegis-proto/proto/aegis_cortex.proto");
    if cortex_proto_path.exists() {
        let proto_src = std::fs::read_to_string(&cortex_proto_path)
            .map_err(|e| format!("Failed to read aegis_cortex.proto: {e}"))?;
        let declared_version: u32 = proto_src
            .lines()
            .find_map(|line| {
                let trimmed = line.trim();
                trimmed
                    .strip_prefix("// proto-version:")
                    .and_then(|v| v.trim().parse::<u32>().ok())
            })
            .ok_or(
                "aegis_cortex.proto is missing a '// proto-version: N' comment — \
                 add one at the top of the file",
            )?;
        if declared_version != EXPECTED_PROTO_VERSION {
            return Err(format!(
                "aegis_cortex.proto version mismatch: expected {EXPECTED_PROTO_VERSION}, \
                 found {declared_version}. Update EXPECTED_PROTO_VERSION in build.rs \
                 and implement any new RPCs before bumping."
            )
            .into());
        }
        println!("cargo:rerun-if-changed={}", cortex_proto_path.display());
    }

    Ok(())
}
