// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A step does not run without a volume it was promised (zaru ITEM-2026).
//!
//! The FUSE daemon mounts a volume on the node, and the engine binds that
//! folder into the container. Where the mount does not reach the engine's
//! mount namespace, or the daemon has ended meanwhile, the engine binds the
//! empty folder underneath and says nothing: `cp -a /workspace/. /src/` then
//! succeeds with no file, and a test run over nothing can end green.
//!
//! So before the container starts the engine is asked what it sees at each
//! volume's path. The root of every volume carries [`VOLUME_ROOT_MTIME`],
//! which no folder of a node does, so a volume that is empty is told from
//! one that is not there.

use bollard::Docker;

use crate::domain::runtime::{ContainerStepError, ContainerVolumeMount};
use crate::infrastructure::fuse::daemon::VOLUME_ROOT_MTIME;

/// Refuse the created, not yet started `container` when the engine does not
/// see one of `volumes` at its path.
pub(crate) async fn refuse_missing_volumes(
    docker: &Docker,
    container: &str,
    volumes: &[ContainerVolumeMount],
) -> Result<(), ContainerStepError> {
    for volume in volumes {
        if let Err(why) = seen(docker, container, &volume.mount_path).await {
            let refusal = ContainerStepError::VolumeMountFailed {
                volume: volume.name.clone(),
                error: format!(
                    "{} is not there, so the step was not run: {why}. Run it again; if it \
                     fails again, an operator of AEGIS checks the FUSE daemon of the node it \
                     ran on",
                    volume.mount_path
                ),
            };
            tracing::error!(
                container_id = %container,
                volume_name = %volume.name,
                mount_path = %volume.mount_path,
                error = %refusal,
                "the container engine does not see a step's volume; the step is not run"
            );
            return Err(refusal);
        }
    }
    Ok(())
}

/// How often the engine was asked for a volume, by what it answered.
pub const VOLUME_CHECKS_METRIC: &str = "aegis_volume_checks_total";

const SEEN: &str = "seen";
const MISSING: &str = "missing";
/// The answer could not be read, so the container started unchecked.
const UNREAD: &str = "unread";

/// Report every answer at 0 from the start: a counter that is born at 1 shows
/// an alert rule no increase.
pub fn register_volume_check_metrics() {
    for outcome in [SEEN, MISSING, UNREAD] {
        metrics::counter!(VOLUME_CHECKS_METRIC, "outcome" => outcome).absolute(0);
    }
}

fn count(outcome: &'static str) {
    metrics::counter!(VOLUME_CHECKS_METRIC, "outcome" => outcome).increment(1);
}

/// Whether the engine sees a volume's root at `path` in the created, not yet
/// started `container`; why not, when it does not.
pub(crate) async fn seen(docker: &Docker, container: &str, path: &str) -> Result<(), String> {
    let asked = docker
        .get_container_archive_info(
            container,
            Some(bollard::query_parameters::ContainerArchiveInfoOptions {
                path: path.to_string(),
            }),
        )
        .await;
    match asked {
        Ok(stat) if is_volume_root(stat.modification_time.as_deref()) => {
            count(SEEN);
            Ok(())
        }
        Ok(_) => {
            count(MISSING);
            Err(
                "the container engine sees a folder of the node in its place. The volume's mount \
                 did not reach the engine, or the FUSE daemon ended"
                    .to_string(),
            )
        }
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code,
            message,
        }) => {
            count(MISSING);
            Err(format!(
                "the container engine could not look at it (HTTP {status_code} {message})"
            ))
        }
        // The engine answered, or is gone and will not start the container
        // either: no proof that the volume is missing.
        Err(e) => {
            count(UNREAD);
            tracing::warn!(container_id = %container, path, error = %e, "what the container engine sees at a volume's path could not be read; the container starts unchecked");
            Ok(())
        }
    }
}

/// Whether `modified`, as the engine gives it in the node's own time zone, is
/// the mark of a volume's root.
fn is_volume_root(modified: Option<&str>) -> bool {
    modified
        .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
        .is_some_and(|time| std::time::SystemTime::from(time) == VOLUME_ROOT_MTIME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::execution::ExecutionId;
    use crate::infrastructure::aegis_runtime_proto as proto;
    use axum::http::{Method, StatusCode, Uri};
    use axum::response::{IntoResponse, Response};
    use base64::Engine as _;
    use std::sync::{Arc, Mutex};

    /// A volume's root, as Podman 4.9.3 gives it in the zone of its node.
    const ROOT: &str = "1969-12-31T16:00:00-08:00";
    /// The empty folder underneath a mount the engine does not see.
    const FOLDER: &str = "2026-12-23T11:21:58.680828482-08:00";

    struct Engine {
        docker: Docker,
        asked: Arc<Mutex<Vec<String>>>,
        _dir: tempfile::TempDir,
    }

    impl Engine {
        fn was_asked(&self, what: &str) -> bool {
            self.asked.lock().unwrap().iter().any(|asked| asked == what)
        }
    }

    /// An engine with every image that creates container `c1` and sees a
    /// folder modified at `modified` at every path of it; none, for `None`.
    async fn engine(modified: Option<&'static str>) -> Engine {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            let seen = seen.clone();
            async move { answer(&method, uri.path(), modified, &seen) }
        });
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker =
            Docker::connect_with_unix(socket.to_str().unwrap(), 5, bollard::API_DEFAULT_VERSION)
                .unwrap();
        Engine {
            docker,
            asked,
            _dir: dir,
        }
    }

    fn answer(
        method: &Method,
        path: &str,
        modified: Option<&str>,
        asked: &Mutex<Vec<String>>,
    ) -> Response {
        // `/v1.xx/containers/c1/start` is kept as `POST containers/c1/start`.
        let route = path.splitn(3, '/').nth(2).unwrap_or_default();
        asked.lock().unwrap().push(format!("{method} {route}"));
        match (method.as_str(), route, modified) {
            ("GET", route, _) if route.starts_with("images/") => {
                (StatusCode::OK, r#"{"Id":"sha256:0","Config":{"User":""}}"#).into_response()
            }
            ("POST", "containers/create", _) => {
                (StatusCode::CREATED, r#"{"Id":"c1","Warnings":[]}"#).into_response()
            }
            // The connection is the container's output from here on; it ends
            // with nothing written.
            ("POST", "containers/c1/attach", _) => (
                StatusCode::SWITCHING_PROTOCOLS,
                [
                    ("Connection", "Upgrade"),
                    ("Upgrade", "tcp"),
                    ("Content-Type", "application/vnd.docker.multiplexed-stream"),
                ],
            )
                .into_response(),
            ("HEAD", "containers/c1/archive", Some(modified)) => {
                let stat = serde_json::json!({
                    "name": "workspace",
                    "size": 4096,
                    "mode": 2_147_484_141_u32,
                    "mtime": modified,
                    "linkTarget": "/workspace",
                });
                let stat = base64::engine::general_purpose::STANDARD.encode(stat.to_string());
                (StatusCode::OK, [("X-Docker-Container-Path-Stat", stat)]).into_response()
            }
            _ => (
                StatusCode::NOT_FOUND,
                r#"{"message":"not in the stand-in"}"#,
            )
                .into_response(),
        }
    }

    fn workspace(name: String) -> ContainerVolumeMount {
        ContainerVolumeMount {
            name,
            mount_path: "/workspace".to_string(),
            read_only: true,
        }
    }

    /// The mark is the root's and not its files', so an empty volume passes.
    #[tokio::test]
    async fn a_volume_the_engine_sees_passes_in_any_time_zone() {
        for modified in [ROOT, "1970-01-01T00:00:00Z"] {
            let engine = engine(Some(modified)).await;
            let checked =
                refuse_missing_volumes(&engine.docker, "c1", &[workspace("tree".to_string())])
                    .await;
            assert!(checked.is_ok(), "{modified}: {checked:?}");
            assert!(engine.was_asked("HEAD containers/c1/archive"));
        }
    }

    #[tokio::test]
    async fn a_folder_of_the_node_or_nothing_in_a_volumes_place_is_refused_by_name() {
        for modified in [Some(FOLDER), None] {
            let engine = engine(modified).await;
            match refuse_missing_volumes(&engine.docker, "c1", &[workspace("tree".to_string())])
                .await
            {
                Err(ContainerStepError::VolumeMountFailed { volume, error }) => {
                    assert_eq!(volume, "tree");
                    assert!(error.starts_with("/workspace is not there"), "{error}");
                    assert!(error.contains("was not run"), "{error}");
                }
                other => panic!("{modified:?}: expected a refusal, got {other:?}"),
            }
        }
    }

    /// zaru ITEM-2026: a check that could not be made lets the container start, so
    /// it is counted, as every other answer is.
    #[tokio::test]
    async fn every_answer_is_counted_also_one_that_cannot_be_read() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let scrape = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        register_volume_check_metrics();
        for outcome in [SEEN, MISSING, UNREAD] {
            let line = format!("aegis_volume_checks_total{{outcome=\"{outcome}\"}} 0");
            assert!(scrape.render().contains(&line), "{}", scrape.render());
        }

        let volumes = [workspace("tree".to_string())];
        let gone = engine(Some(ROOT)).await;
        std::fs::remove_file(gone._dir.path().join("engine.sock")).unwrap();
        for engine in [
            &engine(Some(ROOT)).await,
            &engine(Some(FOLDER)).await,
            &gone,
        ] {
            let _ = refuse_missing_volumes(&engine.docker, "c1", &volumes).await;
        }
        for outcome in [SEEN, MISSING, UNREAD] {
            let line = format!("aegis_volume_checks_total{{outcome=\"{outcome}\"}} 1");
            assert!(scrape.render().contains(&line), "{}", scrape.render());
        }
    }

    /// A FUSE daemon that says every volume is mounted.
    struct Mounts(Arc<Mutex<Vec<String>>>);

    #[tonic::async_trait]
    impl proto::fuse_mount_service_server::FuseMountService for Mounts {
        async fn mount(
            &self,
            request: tonic::Request<proto::FuseMountRequest>,
        ) -> Result<tonic::Response<proto::FuseMountResponse>, tonic::Status> {
            Ok(tonic::Response::new(proto::FuseMountResponse {
                mountpoint: format!("/tmp/aegis-fuse-mounts/{}", request.into_inner().volume_id),
            }))
        }

        async fn unmount(
            &self,
            request: tonic::Request<proto::FuseUnmountRequest>,
        ) -> Result<tonic::Response<proto::FuseUnmountResponse>, tonic::Status> {
            self.0.lock().unwrap().push(request.into_inner().volume_id);
            Ok(tonic::Response::new(proto::FuseUnmountResponse {
                unmounted: true,
            }))
        }

        async fn health(
            &self,
            _request: tonic::Request<proto::FuseHealthRequest>,
        ) -> Result<tonic::Response<proto::FuseHealthResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in the stand-in"))
        }
    }

    /// One step with a volume at /workspace on `engine`: how it ended, and the
    /// volumes unmounted after it.
    async fn run_a_step(engine: &Engine) -> (Result<(), ContainerStepError>, Vec<String>, String) {
        use crate::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
        use crate::domain::fsal::FsalAccessPolicy;
        use crate::domain::runtime::{ContainerStepConfig, ContainerStepRunner};
        use crate::domain::volume::VolumeId;
        use crate::infrastructure::container_step_runner::{
            ContainerStepRunnerConfig, ContainerStepRunnerImpl,
        };
        use crate::infrastructure::event_bus::EventBus;
        use crate::infrastructure::image_manager::{
            NodeConfigCredentialResolver, StandardDockerImageManager,
        };
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};

        let unmounted = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let daemon = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(
                    proto::fuse_mount_service_server::FuseMountServiceServer::new(Mounts(
                        unmounted.clone(),
                    )),
                )
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let client = proto::fuse_mount_service_client::FuseMountServiceClient::connect(format!(
            "http://{daemon}"
        ))
        .await
        .unwrap();

        let (volume_id, execution_id) = (VolumeId::new(), ExecutionId::new());
        let registry = Arc::new(NfsVolumeRegistry::new());
        registry.register(VolumeRegistration {
            volume_id,
            execution_id,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: FsalAccessPolicy::for_step_volume(true),
            mount_point: std::path::PathBuf::from("/workspace"),
            remote_path: format!("/volumes/{}", volume_id.0),
        });
        let bus = Arc::new(EventBus::new(64));
        let runner = ContainerStepRunnerImpl::new(
            engine.docker.clone(),
            Arc::new(StandardDockerImageManager::new(
                engine.docker.clone(),
                Arc::new(NodeConfigCredentialResolver::new(vec![])),
            )),
            ContainerStepRunnerConfig {
                network_mode: None,
                fuse_daemon: None,
                fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
                fuse_mount_client: Some(client),
            },
            bus.clone(),
            Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                bus,
            )),
            registry,
            None,
        );
        let ended = runner
            .run_step(ContainerStepConfig {
                name: "test".to_string(),
                image: "node:24-slim".to_string(),
                image_pull_policy: crate::domain::shared_kernel::ImagePullPolicy::IfNotPresent,
                entrypoint: None,
                command: vec!["true".to_string()],
                stdin: None,
                env: std::collections::HashMap::new(),
                workdir: None,
                volumes: vec![workspace(volume_id.0.to_string())],
                resources: None,
                registry_credentials: None,
                tenant_id: None,
                execution_id,
                state_name: crate::domain::workflow::StateName::new("TEST").unwrap(),
                read_only_root_filesystem: false,
                run_as_user: None,
                network_mode: None,
                run_endpoint: None,
                workflow_execution_id: None,
                files: Vec::new(),
                restore: Vec::new(),
                collect: Vec::new(),
                output: crate::domain::step_output::KeptOutput::beginning(),
            })
            .await
            .map(|_| ());
        let unmounted = unmounted.lock().unwrap().clone();
        (ended, unmounted, volume_id.0.to_string())
    }

    #[tokio::test]
    async fn a_step_whose_volume_the_engine_does_not_see_is_never_started() {
        let engine = engine(Some(FOLDER)).await;
        let (ended, unmounted, volume) = run_a_step(&engine).await;
        assert!(
            matches!(ended, Err(ContainerStepError::VolumeMountFailed { .. })),
            "{ended:?}"
        );
        assert!(engine.was_asked("POST containers/create"));
        assert!(!engine.was_asked("POST containers/c1/attach"));
        assert!(!engine.was_asked("POST containers/c1/start"));
        assert!(engine.was_asked("DELETE containers/c1"), "it is removed");
        assert_eq!(unmounted, vec![volume], "its volume is unmounted");
    }

    #[tokio::test]
    async fn a_step_whose_volume_the_engine_sees_is_started() {
        let engine = engine(Some(ROOT)).await;
        let (ended, _, _) = run_a_step(&engine).await;
        assert!(engine.was_asked("POST containers/c1/attach"));
        assert!(engine.was_asked("POST containers/c1/start"));
        // The stand-in starts nothing, and the step ends with that.
        assert!(
            matches!(&ended, Err(ContainerStepError::DockerError(e)) if e.starts_with("start_container")),
            "{ended:?}"
        );
    }
}
