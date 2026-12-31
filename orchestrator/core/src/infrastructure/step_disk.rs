// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The disk that workflow steps write to, and what each step holds of it, as
//! the container engine says.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use bollard::models::ContainerSummary;
use bollard::query_parameters::{KillContainerOptions, ListContainersOptionsBuilder};
use bollard::Docker;
use serde_json::Value;

use crate::application::disk_reserve::{StepContainer, StepDisk};
use crate::domain::disk_reserve::{DiskSpace, Space};
use crate::infrastructure::container_step_runner::{
    SERVICE_CONTAINER_PREFIX, STEP_CONTAINER_PREFIX, STEP_RUN_LABEL, STEP_STATE_LABEL,
};

/// How long the engine has to say what its volumes hold. It may be slow with
/// many images; the steps' own files are then all that counts.
const VOLUMES_WITHIN: Duration = Duration::from_secs(20);

/// The disk with the container engine's store: `/` of this process lies on it.
pub struct EngineDisk;

impl DiskSpace for EngineDisk {
    fn space(&self) -> Option<Space> {
        crate::infrastructure::host_metrics::root_space()
    }
}

/// [`StepDisk`] of a container engine.
pub struct EngineStepDisk {
    docker: Docker,
    /// The engine's Unix socket, where the node names one. Without it, what
    /// steps hold in volumes of their images is not counted.
    socket: Option<PathBuf>,
}

impl EngineStepDisk {
    pub fn new(docker: Docker, socket: Option<PathBuf>) -> Self {
        Self { docker, socket }
    }

    async fn volumes(&self) -> HashMap<String, u64> {
        let Some(socket) = &self.socket else {
            return HashMap::new();
        };
        let failed = match tokio::time::timeout(VOLUMES_WITHIN, disk_usage(socket)).await {
            Ok(Ok(usage)) => return volume_sizes(&usage),
            Ok(Err(e)) => e.to_string(),
            Err(_) => "no answer in time".to_string(),
        };
        tracing::warn!(error = %failed, "the engine did not say what its volumes hold; only the steps' own files are counted");
        HashMap::new()
    }
}

#[async_trait]
impl StepDisk for EngineStepDisk {
    async fn running(&self) -> Result<Vec<StepContainer>, String> {
        // `all` is not set, so only running containers are listed.
        let options = ListContainersOptionsBuilder::new().size(true).build();
        let (listed, volumes) = tokio::join!(
            self.docker.list_containers(Some(options)),
            self.volumes()
        );
        Ok(listed
            .map_err(|e| e.to_string())?
            .iter()
            .filter_map(|container| step_container(container, &volumes))
            .collect())
    }

    async fn stop(&self, id: &str) -> Result<(), String> {
        let options = KillContainerOptions {
            signal: "SIGKILL".to_string(),
        };
        self.docker
            .kill_container(id, Some(options))
            .await
            .map_err(|e| e.to_string())
    }
}

/// `container` when it is a step's or a service's: it has the name core gives
/// those and the labels core puts on them. An image can set labels and no
/// name, so the name says which of the two it is.
fn step_container(
    container: &ContainerSummary,
    volumes: &HashMap<String, u64>,
) -> Option<StepContainer> {
    let labels = container.labels.as_ref()?;
    let named = |prefix: &str| {
        container
            .names
            .iter()
            .flatten()
            .any(|name| name.trim_start_matches('/').starts_with(prefix))
    };
    let service = named(SERVICE_CONTAINER_PREFIX);
    let (run, state) = if service {
        (
            "ai.100monkeys.aegis.execution",
            "ai.100monkeys.aegis.state",
        )
    } else if named(STEP_CONTAINER_PREFIX) {
        (STEP_RUN_LABEL, STEP_STATE_LABEL)
    } else {
        return None;
    };
    let in_volumes = container
        .mounts
        .iter()
        .flatten()
        .filter_map(|mount| mount.name.as_deref())
        .filter(|name| is_unnamed(name))
        .filter_map(|name| volumes.get(name))
        .fold(0, |sum: u64, size| sum.saturating_add(*size));
    let own = container.size_rw.and_then(|size| u64::try_from(size).ok());
    Some(StepContainer {
        id: container.id.clone()?,
        service,
        run: labels.get(run)?.clone(),
        state: labels.get(state)?.clone(),
        holds: own.unwrap_or_default().saturating_add(in_volumes),
    })
}

/// Whether the engine made the volume for one container, for a `VOLUME` of its
/// image: its name is 64 hex digits. One with a name of its own may be shared.
fn is_unnamed(volume: &str) -> bool {
    volume.len() == 64 && volume.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The size of each volume in the engine's answer to `/system/df`.
fn volume_sizes(usage: &Value) -> HashMap<String, u64> {
    let volumes = usage["Volumes"].as_array().into_iter().flatten();
    volumes
        .filter_map(|volume| {
            let size = volume["UsageData"]["Size"].as_u64()?;
            Some((volume["Name"].as_str()?.to_string(), size))
        })
        .collect()
}

/// The engine's `/system/df`. Podman's answer lacks fields that `bollard`
/// needs, so it is read here as it comes.
#[cfg(unix)]
async fn disk_usage(socket: &Path) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    use http_body_util::{BodyExt, Empty};

    let stream = tokio::net::UnixStream::connect(socket).await?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await?;
    // It ends by itself once `sender` is gone.
    tokio::spawn(connection);
    let request = hyper::Request::get("/system/df?type=volume")
        .header(hyper::header::HOST, "engine")
        .body(Empty::<bytes::Bytes>::new())?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the engine answered {status}").into());
    }
    let answer = response.into_body().collect().await?.to_bytes();
    Ok(serde_json::from_slice(&answer)?)
}

#[cfg(not(unix))]
async fn disk_usage(_socket: &Path) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    Err("this system has no Unix sockets".into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use axum::http::{StatusCode, Uri};
    use serde_json::json;
    use std::sync::Arc;

    /// An engine with production's containers beside a step and a service.
    fn containers() -> Value {
        let unnamed = "a".repeat(64);
        json!([
            {
                "Id": "step", "Names": ["/aegis-step-1"], "SizeRw": 5_000,
                "Labels": {"aegis.ai/step-run": "run-1", "aegis.ai/step-state": "CHECK"},
            },
            {
                "Id": "service", "Names": ["/aegis-service-1-check-postgres"], "SizeRw": 10,
                "Labels": {
                    "ai.100monkeys.aegis.execution": "run-1",
                    "ai.100monkeys.aegis.state": "CHECK",
                    // Its image's own, which says nothing.
                    "aegis.ai/step-run": "another", "aegis.ai/step-state": "OTHER",
                },
                "Mounts": [
                    {"Type": "volume", "Name": unnamed},
                    {"Type": "volume", "Name": "shared"},
                    {"Type": "bind", "Source": "/a", "Destination": "/b"},
                ],
            },
            {
                "Id": "core", "Names": ["/aegis-core-aegis-runtime"], "SizeRw": 90_000,
                "Labels": {"aegis.ai/step-run": "run-1", "aegis.ai/step-state": "CHECK"},
            },
            {"Id": "unlabelled", "Names": ["/aegis-step-2"], "SizeRw": 90_000, "Labels": {}},
            {"Id": "postgres", "Names": ["/aegis-database-postgres"], "SizeRw": 90_000},
        ])
    }

    #[tokio::test]
    async fn only_steps_and_services_are_seen_with_what_they_hold() {
        let killed = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let seen = killed.clone();
        let app = axum::Router::new().fallback(move |uri: Uri| {
            let seen = seen.clone();
            async move {
                let path = uri.path();
                if path.ends_with("/containers/json") {
                    assert!(uri.query().unwrap_or_default().contains("size=true"));
                    (StatusCode::OK, containers().to_string())
                } else if path.ends_with("/system/df") {
                    let usage = json!({"Volumes": [
                        {"Name": "a".repeat(64), "UsageData": {"Size": 7_000, "RefCount": 1}},
                        {"Name": "shared", "UsageData": {"Size": 80_000}},
                    ]});
                    (StatusCode::OK, usage.to_string())
                } else {
                    seen.lock().push(uri.to_string());
                    (StatusCode::NO_CONTENT, String::new())
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker =
            Docker::connect_with_unix(socket.to_str().unwrap(), 10, bollard::API_DEFAULT_VERSION)
                .unwrap();
        let of = |id: &str, service, holds| StepContainer {
            id: id.to_string(),
            service,
            run: "run-1".to_string(),
            state: "CHECK".to_string(),
            holds,
        };

        let engine = EngineStepDisk::new(docker.clone(), Some(socket));
        assert_eq!(
            engine.running().await.unwrap(),
            vec![of("step", false, 5_000), of("service", true, 7_010)]
        );
        engine.stop("step").await.unwrap();
        let killed = killed.lock().clone();
        assert_eq!(killed.len(), 1);
        assert!(killed[0].contains("/containers/step/kill"), "{killed:?}");
        assert!(killed[0].contains("signal=SIGKILL"), "{killed:?}");

        // An engine that does not say what volumes hold is still of use.
        let without = EngineStepDisk::new(docker, Some(dir.path().join("none.sock")));
        assert_eq!(
            without.running().await.unwrap(),
            vec![of("step", false, 5_000), of("service", true, 10)]
        );
    }

    #[test]
    fn this_machines_disk_is_read() {
        let space = EngineDisk.space().expect("this machine has a disk");
        assert!(space.total > 0 && space.available <= space.total);
    }
}
