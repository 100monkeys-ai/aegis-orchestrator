// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

//! A container state's services (AEGIS ADR-169, Update of 2026-12-19, where a
//! service is declared).
//!
//! The worker asks for a state's services before the state's steps and asks
//! to stop them when the state ends, whatever its outcome. Each service is a
//! container on the run's service network. The state's steps start once
//! every declared port of every service accepts a TCP connection from the
//! network layer. A step reaches a service only through the network layer,
//! under a `network.peers` rule: the services' addresses are the state's
//! peers, which [`StatePeers`] hands to each step's binding. A run's services
//! still running when the run ends are removed with it.

use crate::domain::runtime::RunEndpoint;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{ContainerService, StateName};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// How long a state's services have to open their ports, at most.
pub const SERVICES_READY_WITHIN: Duration = Duration::from_secs(600);

/// How often a service's ports are tried while it starts.
const READINESS_POLL: Duration = Duration::from_millis(500);

/// A service's container, as an engine starts, inspects and removes it.
#[async_trait::async_trait]
pub trait ServiceContainers: Send + Sync {
    /// Start `service` of `state` in run `execution_id` at `endpoint`; the
    /// container's id.
    async fn start_service(
        &self,
        execution_id: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        service: &ContainerService,
        endpoint: &RunEndpoint,
    ) -> Result<String, String>;
    /// Why the container is no longer running, or `None` while it runs.
    async fn exited(&self, container_id: &str) -> Option<String>;
    /// Remove the container, running or not.
    async fn remove_service(&self, container_id: &str);
}

/// A service's place on the run's service network.
#[async_trait::async_trait]
pub trait ServiceNetworks: Send + Sync {
    /// Place `service` on run `run`'s service network, bound to its own
    /// egress policy as the run's context bounds it.
    async fn place_service(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        service: &ContainerService,
    ) -> Result<RunEndpoint, String>;
    /// Give the service's address back.
    async fn release_service(&self, run: uuid::Uuid, endpoint: &RunEndpoint);
    /// Whether `address` accepts a TCP connection from the network layer.
    async fn accepts(&self, run: uuid::Uuid, address: SocketAddr) -> Result<(), String>;
}

/// Each running state's services, by peer name, at their addresses on the
/// run's service network: what a step of the state may reach under its
/// `peers` rules.
#[derive(Default)]
pub struct StatePeers {
    peers: parking_lot::RwLock<HashMap<(uuid::Uuid, String), HashMap<String, IpAddr>>>,
}

impl StatePeers {
    pub fn new() -> Self {
        Self::default()
    }

    /// The peers of `state` in run `run`: none when it runs no services.
    pub fn of(&self, run: uuid::Uuid, state: &StateName) -> HashMap<String, IpAddr> {
        self.peers
            .read()
            .get(&(run, state.as_str().to_string()))
            .cloned()
            .unwrap_or_default()
    }

    fn set(&self, run: uuid::Uuid, state: &StateName, peers: HashMap<String, IpAddr>) {
        self.peers
            .write()
            .insert((run, state.as_str().to_string()), peers);
    }

    fn clear(&self, run: uuid::Uuid, state: &StateName) {
        self.peers
            .write()
            .remove(&(run, state.as_str().to_string()));
    }
}

/// A service the use case started, as it is answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedService {
    pub name: String,
    pub address: Ipv4Addr,
}

struct RunningService {
    name: String,
    container_id: Option<String>,
    endpoint: RunEndpoint,
    /// The tenant the state's services were started in; only a stop in
    /// that tenant removes them (ITEM-73).
    tenant_id: TenantId,
}

/// Starts and removes container states' services.
pub struct StateServicesUseCase {
    containers: Arc<dyn ServiceContainers>,
    networks: parking_lot::RwLock<Option<Arc<dyn ServiceNetworks>>>,
    peers: Arc<StatePeers>,
    ready_within: Duration,
    running: tokio::sync::Mutex<HashMap<(uuid::Uuid, String), Vec<RunningService>>>,
    /// This node's image store, which says which run built an unpushed
    /// image (aegis-architecture ITEM-287). Unset: a service naming an image
    /// only the store holds is refused.
    local_images: parking_lot::RwLock<Option<Arc<dyn crate::domain::image_build::LocalImages>>>,
}

impl StateServicesUseCase {
    pub fn new(containers: Arc<dyn ServiceContainers>, peers: Arc<StatePeers>) -> Self {
        Self {
            containers,
            networks: parking_lot::RwLock::new(None),
            peers,
            ready_within: SERVICES_READY_WITHIN,
            running: tokio::sync::Mutex::new(HashMap::new()),
            local_images: parking_lot::RwLock::new(None),
        }
    }

    /// Read which run built each unpushed image from `images`, this node's
    /// store (aegis-architecture ITEM-287).
    pub fn set_local_images(&self, images: Arc<dyn crate::domain::image_build::LocalImages>) {
        *self.local_images.write() = Some(images);
    }

    /// The node's run network layer; with none, every service is refused,
    /// as every step is (ADR-169 D8).
    pub fn set_service_networks(&self, networks: Arc<dyn ServiceNetworks>) {
        *self.networks.write() = Some(networks);
    }

    /// The peers every step's binding reads.
    pub fn peers(&self) -> Arc<StatePeers> {
        self.peers.clone()
    }

    #[cfg(test)]
    fn with_ready_within(mut self, ready_within: Duration) -> Self {
        self.ready_within = ready_within;
        self
    }

    /// Start `services` of `state` in run `run` and answer once every
    /// declared port of every one accepts a TCP connection from the network
    /// layer. Asked again while they run, answers the same and starts nothing.
    /// A service that does not start, exits or does not open its ports in
    /// time fails the state with `service <name> of state <STATE> did not
    /// start: <reason>`, and every service of the state is removed.
    pub async fn start(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        services: &[ContainerService],
    ) -> Result<Vec<StartedService>, String> {
        let key = (run, state.as_str().to_string());
        let mut running = self.running.lock().await;
        if let Some(started) = running.get(&key) {
            return Ok(started
                .iter()
                .map(|s| StartedService {
                    name: s.name.clone(),
                    address: s.endpoint.address,
                })
                .collect());
        }
        let networks = self.networks.read().clone().ok_or_else(|| {
            "this node has no network layer (spec.network_layer), so it runs no service".to_string()
        })?;
        let did_not_start = |name: &str, reason: String| {
            format!("service {name} of state {state} did not start: {reason}")
        };

        // aegis-architecture ITEM-287: a service's image that only this
        // node's store holds starts only for the run that built it, checked
        // for every service before any starts.
        let local_images = self.local_images.read().clone();
        for service in services {
            crate::domain::image_build::admit_local_image(
                local_images.as_deref(),
                &service.image,
                run,
            )
            .await
            .map_err(|e| did_not_start(&service.name, e))?;
        }

        let mut started: Vec<RunningService> = Vec::new();
        let outcome: Result<(), String> = async {
            for service in services {
                let endpoint = networks
                    .place_service(run, tenant_id, state, service)
                    .await
                    .map_err(|e| did_not_start(&service.name, e))?;
                started.push(RunningService {
                    name: service.name.clone(),
                    container_id: None,
                    endpoint: endpoint.clone(),
                    tenant_id: tenant_id.clone(),
                });
                let id = self
                    .containers
                    .start_service(run, tenant_id, state, service, &endpoint)
                    .await
                    .map_err(|e| did_not_start(&service.name, e))?;
                started.last_mut().expect("just pushed").container_id = Some(id);
            }
            self.wait_until_ready(run, services, &started, networks.as_ref(), &did_not_start)
                .await
        }
        .await;

        if let Err(error) = outcome {
            warn!(execution_id = %run, state = %state, error = %error, "a state's services did not start");
            self.remove(run, started, networks.as_ref()).await;
            return Err(error);
        }
        let answered = started
            .iter()
            .map(|s| StartedService {
                name: s.name.clone(),
                address: s.endpoint.address,
            })
            .collect();
        self.peers.set(
            run,
            state,
            started
                .iter()
                .map(|s| (s.name.clone(), IpAddr::V4(s.endpoint.address)))
                .collect(),
        );
        info!(execution_id = %run, state = %state, services = started.len(), "a state's services are ready");
        running.insert(key, started);
        Ok(answered)
    }

    async fn wait_until_ready(
        &self,
        run: uuid::Uuid,
        services: &[ContainerService],
        started: &[RunningService],
        networks: &dyn ServiceNetworks,
        did_not_start: &(dyn Fn(&str, String) -> String + Sync),
    ) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + self.ready_within;
        let mut waiting: Vec<(usize, u16)> = services
            .iter()
            .enumerate()
            .flat_map(|(i, s)| s.ports.iter().map(move |p| (i, *p)))
            .collect();
        let mut last_refusal: HashMap<usize, String> = HashMap::new();
        loop {
            let mut still = Vec::new();
            for (i, port) in waiting {
                let address = SocketAddr::new(IpAddr::V4(started[i].endpoint.address), port);
                match networks.accepts(run, address).await {
                    Ok(()) => {}
                    Err(e) => {
                        last_refusal.insert(i, format!("port {port}: {e}"));
                        still.push((i, port));
                    }
                }
            }
            if still.is_empty() {
                return Ok(());
            }
            for (i, _) in &still {
                let id = started[*i].container_id.as_deref().unwrap_or_default();
                if let Some(reason) = self.containers.exited(id).await {
                    return Err(did_not_start(&services[*i].name, reason));
                }
            }
            if tokio::time::Instant::now() >= deadline {
                let (i, port) = still[0];
                let detail = last_refusal
                    .remove(&i)
                    .unwrap_or_else(|| format!("port {port} is not open"));
                return Err(did_not_start(
                    &services[i].name,
                    format!(
                        "port {port} did not accept a connection within {}s ({detail})",
                        self.ready_within.as_secs()
                    ),
                ));
            }
            waiting = still;
            tokio::time::sleep(READINESS_POLL).await;
        }
    }

    /// Remove the services of `state` in run `run`, acting in `tenant_id`;
    /// how many were removed. A state with none running is a no-op, and so
    /// is one whose services were started in another tenant: they, their
    /// addresses and their peers are kept (ITEM-73).
    pub async fn stop(&self, run: uuid::Uuid, tenant_id: &TenantId, state: &StateName) -> usize {
        self.remove_state(run, Some(tenant_id), state).await
    }

    /// Remove the services of `state` in run `run`; with `owner`, only when
    /// every one of them was started in that tenant.
    async fn remove_state(
        &self,
        run: uuid::Uuid,
        owner: Option<&TenantId>,
        state: &StateName,
    ) -> usize {
        let started = {
            let mut running = self.running.lock().await;
            let key = (run, state.as_str().to_string());
            if let (Some(owner), Some(started)) = (owner, running.get(&key)) {
                if started.iter().any(|s| &s.tenant_id != owner) {
                    warn!(execution_id = %run, state = %state, "a stop in a tenant other than the state's removed nothing");
                    return 0;
                }
            }
            running.remove(&key)
        };
        self.peers.clear(run, state);
        let Some(started) = started else {
            return 0;
        };
        let count = started.len();
        let networks = self.networks.read().clone();
        match networks {
            Some(networks) => self.remove(run, started, networks.as_ref()).await,
            None => {
                for service in started {
                    if let Some(id) = service.container_id {
                        self.containers.remove_service(&id).await;
                    }
                }
            }
        }
        info!(execution_id = %run, state = %state, removed = count, "a state's services are removed");
        count
    }

    /// Remove every service of run `run` still running, at the run's end.
    pub async fn stop_run(&self, run: uuid::Uuid) -> usize {
        let states: Vec<String> = self
            .running
            .lock()
            .await
            .keys()
            .filter(|(r, _)| *r == run)
            .map(|(_, state)| state.clone())
            .collect();
        let mut removed = 0;
        for state in states {
            if let Ok(state) = StateName::new(&state) {
                removed += self.remove_state(run, None, &state).await;
            }
        }
        removed
    }

    async fn remove(
        &self,
        run: uuid::Uuid,
        started: Vec<RunningService>,
        networks: &dyn ServiceNetworks,
    ) {
        for service in started {
            if let Some(id) = &service.container_id {
                self.containers.remove_service(id).await;
            }
            networks.release_service(run, &service.endpoint).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct FakeContainers {
        started: parking_lot::Mutex<Vec<String>>,
        removed: parking_lot::Mutex<Vec<String>>,
        /// Services whose container exits with this reason.
        exits: HashMap<String, String>,
        /// Services whose container refuses to start.
        refuses: Vec<String>,
    }

    #[async_trait::async_trait]
    impl ServiceContainers for FakeContainers {
        async fn start_service(
            &self,
            _: uuid::Uuid,
            _: &TenantId,
            _: &StateName,
            service: &ContainerService,
            _: &RunEndpoint,
        ) -> Result<String, String> {
            if self.refuses.contains(&service.name) {
                return Err(format!("image {} could not be pulled", service.image));
            }
            self.started.lock().push(service.name.clone());
            Ok(format!("ctr-{}", service.name))
        }
        async fn exited(&self, id: &str) -> Option<String> {
            self.exits.get(id.trim_start_matches("ctr-")).cloned()
        }
        async fn remove_service(&self, id: &str) {
            self.removed.lock().push(id.to_string());
        }
    }

    struct FakeNetworks {
        next: AtomicUsize,
        released: parking_lot::Mutex<Vec<Ipv4Addr>>,
        /// Ports that never open.
        closed: Vec<u16>,
        probes: AtomicUsize,
        /// Ports that open on the second try.
        slow: Vec<u16>,
    }

    impl FakeNetworks {
        fn new(closed: Vec<u16>, slow: Vec<u16>) -> Self {
            Self {
                next: AtomicUsize::new(2),
                released: parking_lot::Mutex::new(Vec::new()),
                closed,
                probes: AtomicUsize::new(0),
                slow,
            }
        }
    }

    #[async_trait::async_trait]
    impl ServiceNetworks for FakeNetworks {
        async fn place_service(
            &self,
            run: uuid::Uuid,
            _: &TenantId,
            _: &StateName,
            _: &ContainerService,
        ) -> Result<RunEndpoint, String> {
            let host = self.next.fetch_add(1, Ordering::SeqCst) as u8;
            Ok(RunEndpoint {
                network: format!("aegis-svc-{run}"),
                address: Ipv4Addr::new(10, 1, 0, host),
                nal_address: Ipv4Addr::new(10, 1, 0, 1),
            })
        }
        async fn release_service(&self, _: uuid::Uuid, endpoint: &RunEndpoint) {
            self.released.lock().push(endpoint.address);
        }
        async fn accepts(&self, _: uuid::Uuid, address: SocketAddr) -> Result<(), String> {
            let n = self.probes.fetch_add(1, Ordering::SeqCst);
            if self.closed.contains(&address.port()) {
                return Err("connection refused".to_string());
            }
            if self.slow.contains(&address.port()) && n == 0 {
                return Err("connection refused".to_string());
            }
            Ok(())
        }
    }

    fn postgres() -> ContainerService {
        ContainerService {
            name: "postgres".to_string(),
            image: "postgres:17".to_string(),
            env: HashMap::from([("POSTGRES_PASSWORD".to_string(), "test".to_string())]),
            command: vec![],
            ports: vec![5432],
            registry_credentials: None,
            network: None,
        }
    }

    fn redis() -> ContainerService {
        ContainerService {
            name: "redis".to_string(),
            image: "redis:7".to_string(),
            env: HashMap::new(),
            command: vec![],
            ports: vec![6379],
            registry_credentials: None,
            network: None,
        }
    }

    fn use_case(
        containers: Arc<FakeContainers>,
        networks: Arc<FakeNetworks>,
    ) -> StateServicesUseCase {
        let use_case = StateServicesUseCase::new(containers, Arc::new(StatePeers::new()))
            .with_ready_within(Duration::from_millis(1200));
        use_case.set_service_networks(networks);
        use_case
    }

    fn test_state() -> StateName {
        StateName::new("TEST").expect("state name")
    }

    #[tokio::test]
    async fn a_states_services_start_and_become_its_steps_peers() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![5432]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();

        let started = services
            .start(
                run,
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect("the services start");

        assert_eq!(
            started,
            vec![
                StartedService {
                    name: "postgres".into(),
                    address: Ipv4Addr::new(10, 1, 0, 2)
                },
                StartedService {
                    name: "redis".into(),
                    address: Ipv4Addr::new(10, 1, 0, 3)
                },
            ]
        );
        let peers = services.peers().of(run, &test_state());
        assert_eq!(
            peers.get("postgres"),
            Some(&IpAddr::V4(Ipv4Addr::new(10, 1, 0, 2)))
        );
        assert_eq!(
            peers.get("redis"),
            Some(&IpAddr::V4(Ipv4Addr::new(10, 1, 0, 3)))
        );
        assert!(services
            .peers()
            .of(run, &StateName::new("OTHER").unwrap())
            .is_empty());

        let again = services
            .start(
                run,
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect("asked again");
        assert_eq!(again, started);
        assert_eq!(
            containers.started.lock().len(),
            2,
            "nothing more is started"
        );
    }

    #[tokio::test]
    async fn the_services_are_removed_when_the_state_ends() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();
        services
            .start(
                run,
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect("the services start");

        assert_eq!(
            services
                .stop(run, &TenantId::consumer(), &test_state())
                .await,
            2
        );

        assert_eq!(
            *containers.removed.lock(),
            vec!["ctr-postgres", "ctr-redis"]
        );
        assert_eq!(networks.released.lock().len(), 2);
        assert!(services.peers().of(run, &test_state()).is_empty());
        assert_eq!(
            services
                .stop(run, &TenantId::consumer(), &test_state())
                .await,
            0,
            "a second stop is a no-op"
        );
    }

    /// ITEM-73: a stop names the tenant it acts in, and a state started in
    /// another tenant keeps its services: nothing is removed or released,
    /// its peers stay, and its own tenant's stop still removes them.
    #[tokio::test]
    async fn a_stop_in_another_tenant_removes_nothing() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();
        let owner = TenantId::from_realm_slug("tenant-b").expect("tenant slug");
        services
            .start(run, &owner, &test_state(), &[postgres(), redis()])
            .await
            .expect("the services start");

        let other = TenantId::from_realm_slug("tenant-a").expect("tenant slug");
        assert_eq!(services.stop(run, &other, &test_state()).await, 0);
        assert!(containers.removed.lock().is_empty());
        assert!(networks.released.lock().is_empty());
        assert!(!services.peers().of(run, &test_state()).is_empty());

        assert_eq!(services.stop(run, &owner, &test_state()).await, 2);
        assert!(services.peers().of(run, &test_state()).is_empty());
    }

    #[tokio::test]
    async fn a_service_that_exits_fails_the_state_and_every_service_is_removed() {
        let containers = Arc::new(FakeContainers {
            exits: HashMap::from([("redis".to_string(), "exited with code 1".to_string())]),
            ..Default::default()
        });
        let networks = Arc::new(FakeNetworks::new(vec![6379], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();

        let error = services
            .start(
                run,
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect_err("the state fails");

        assert_eq!(
            error,
            "service redis of state TEST did not start: exited with code 1"
        );
        assert_eq!(
            *containers.removed.lock(),
            vec!["ctr-postgres", "ctr-redis"]
        );
        assert_eq!(networks.released.lock().len(), 2);
        assert!(services.peers().of(run, &test_state()).is_empty());
    }

    #[tokio::test]
    async fn a_port_that_never_opens_fails_the_state_at_the_bound() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![5432], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();

        let error = services
            .start(run, &TenantId::consumer(), &test_state(), &[postgres()])
            .await
            .expect_err("the state fails");

        assert!(
            error.starts_with(
                "service postgres of state TEST did not start: port 5432 did not accept a connection within 1s"
            ),
            "{error}"
        );
        assert_eq!(*containers.removed.lock(), vec!["ctr-postgres"]);
    }

    #[tokio::test]
    async fn a_service_that_does_not_start_removes_the_ones_before_it() {
        let containers = Arc::new(FakeContainers {
            refuses: vec!["redis".to_string()],
            ..Default::default()
        });
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();

        let error = services
            .start(
                run,
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect_err("the state fails");

        assert_eq!(
            error,
            "service redis of state TEST did not start: image redis:7 could not be pulled"
        );
        assert_eq!(*containers.removed.lock(), vec!["ctr-postgres"]);
        assert_eq!(
            networks.released.lock().len(),
            2,
            "both addresses are given back"
        );
    }

    #[tokio::test]
    async fn a_cancelled_runs_services_are_removed_at_its_end() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        services
            .start(run, &TenantId::consumer(), &test_state(), &[postgres()])
            .await
            .expect("starts");
        services
            .start(
                run,
                &TenantId::consumer(),
                &StateName::new("LINT").unwrap(),
                &[redis()],
            )
            .await
            .expect("starts");
        services
            .start(other, &TenantId::consumer(), &test_state(), &[postgres()])
            .await
            .expect("starts");

        assert_eq!(services.stop_run(run).await, 2);

        let mut removed = containers.removed.lock().clone();
        removed.sort();
        assert_eq!(removed, vec!["ctr-postgres", "ctr-redis"]);
        assert_eq!(
            services.peers().of(other, &test_state()).len(),
            1,
            "another run's are kept"
        );
    }

    #[tokio::test]
    async fn a_node_with_no_network_layer_runs_no_service() {
        let services = StateServicesUseCase::new(
            Arc::new(FakeContainers::default()),
            Arc::new(StatePeers::new()),
        );
        let error = services
            .start(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &test_state(),
                &[postgres()],
            )
            .await
            .expect_err("refused");
        assert!(error.contains("no network layer"), "{error}");
    }
}
