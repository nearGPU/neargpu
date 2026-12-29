use crate::tunnel::TunnelRegistry;
use anyhow::{Context, Result, anyhow};
use dashmap::DashMap;
use neargpu_protocol::{
    EngineKind, NodeRegistrationRequest, PersistedWorkerLease, ProviderKind, ProviderRecord,
    ResolvedDeploymentTopology, WorkerBootstrapPayload,
};
use neargpu_provisioner::{InstanceHandle, SpawnWorkerRequest, build_provider_from_record};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, Notify};
use tracing::{debug, info, warn};
use uuid::Uuid;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn env_timeout_ms(var_name: &str, default_secs: u64) -> u64 {
    let secs = std::env::var(var_name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default_secs);
    secs.saturating_mul(1000)
}

#[derive(Default)]
struct SpawnCorrelation {
    state: std::sync::Mutex<SpawnCorrelationState>,
}

#[derive(Default)]
struct SpawnCorrelationState {
    spawned_instance_id: Option<String>,
    registered_worker: Option<Arc<WarmWorker>>,
}

pub struct WarmWorker {
    pub worker_id: String,
    provider_instance_id: std::sync::RwLock<String>,
    pub deployment_id: String,
    pub model_id: String,
    pub inference_base_url: String,
    pub engine: Option<EngineKind>,
    pub provider_record: ProviderRecord,
    pub explicit_target: Option<String>,
    pub max_concurrent: usize,
    pub idle_timeout_sec: u64,
    pub in_flight: AtomicUsize,
    pub last_active_ms: AtomicU64,
}

impl WarmWorker {
    pub fn mark_active(&self) {
        self.last_active_ms.store(now_epoch_ms(), Ordering::SeqCst);
    }

    pub fn provider_instance_id(&self) -> String {
        self.provider_instance_id
            .read()
            .expect("provider_instance_id lock")
            .clone()
    }

    pub fn set_provider_instance_id(&self, instance_id: String) {
        *self
            .provider_instance_id
            .write()
            .expect("provider_instance_id lock") = instance_id;
    }
}

pub struct ActiveWorkerLease {
    pub worker: Arc<WarmWorker>,
    pub cold_start_ms: u64,
}

impl Drop for ActiveWorkerLease {
    fn drop(&mut self) {
        self.worker.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.worker.mark_active();
    }
}

struct PendingJoin {
    target_provider: Option<String>,
    provider_record: ProviderRecord,
    max_concurrent: usize,
    idle_timeout_sec: u64,
    bootstrap: WorkerBootstrapPayload,
    cancel_watchdog: Arc<Notify>,
    spawn_correlation: Arc<SpawnCorrelation>,
}

struct TargetProvisionState {
    provisioning_count: usize,
    max_replicas: usize,
    last_provision_error: Option<String>,
}

impl Default for TargetProvisionState {
    fn default() -> Self {
        Self {
            provisioning_count: 0,
            max_replicas: 1,
            last_provision_error: None,
        }
    }
}

struct ModelSlot {
    workers: Vec<Arc<WarmWorker>>,
    default_primary_provider_id: Option<String>,
    targets: HashMap<Option<String>, TargetProvisionState>,
    notify: Arc<Notify>,
}

impl Default for ModelSlot {
    fn default() -> Self {
        Self {
            workers: Vec::new(),
            default_primary_provider_id: None,
            targets: HashMap::new(),
            notify: Arc::new(Notify::new()),
        }
    }
}

impl ModelSlot {
    fn target_state_mut(&mut self, target_provider: &Option<String>) -> &mut TargetProvisionState {
        self.targets.entry(target_provider.clone()).or_default()
    }

    fn matching_workers(&self, target_provider: Option<&str>) -> Vec<Arc<WarmWorker>> {
        match target_provider {
            Some(prov) => self
                .workers
                .iter()
                .filter(|w| w.provider_record.id == prov)
                .cloned()
                .collect(),
            None => self
                .workers
                .iter()
                .filter(|w| {
                    w.explicit_target.is_none()
                        || self.default_primary_provider_id.as_deref()
                            == Some(w.provider_record.id.as_str())
                })
                .cloned()
                .collect(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileSummary {
    pub readopted: usize,
    pub terminated: usize,
}

#[derive(Deserialize)]
struct LeasesListResponse {
    #[serde(default)]
    leases: Vec<PersistedWorkerLease>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetWorkerSnapshot {
    pub worker_id: String,
    pub provider_id: String,
    pub provider_kind: ProviderKind,
    pub provider_instance_id: String,
    pub model_id: String,
    pub inference_base_url: String,
    pub in_flight: usize,
    pub max_concurrent: usize,
    pub idle_ms: u64,
    pub idle_timeout_sec: u64,
}

pub struct ScaleToZeroCoordinator {
    http: reqwest::Client,
    control_plane_url: String,
    internal_secret: String,
    gateway_control_url: String,
    cluster_token: Option<String>,
    worker_image: String,
    cold_start_timeout_ms: AtomicU64,
    upstream_header_timeout_ms: AtomicU64,
    upstream_stream_idle_timeout_ms: AtomicU64,
    slots: DashMap<String, Arc<Mutex<ModelSlot>>>,
    pending_joins: DashMap<String, PendingJoin>,
    reconcile_lock: Mutex<()>,
    pub tunnels: Arc<TunnelRegistry>,
}

impl ScaleToZeroCoordinator {
    pub fn new(
        control_plane_url: String,
        internal_secret: String,
        gateway_control_url: String,
        cluster_token: Option<String>,
    ) -> Arc<Self> {
        let normalized_cluster_token = cluster_token.filter(|t| !t.trim().is_empty());
        let coord = Arc::new(Self {
            http: reqwest::Client::new(),
            control_plane_url: control_plane_url.trim_end_matches('/').to_string(),
            internal_secret,
            gateway_control_url,
            cluster_token: normalized_cluster_token,
            worker_image: std::env::var("WORKER_CONTAINER_IMAGE")
                .unwrap_or_else(|_| "ghcr.io/neargpu/node-agent:latest".to_string()),
            cold_start_timeout_ms: AtomicU64::new(env_timeout_ms("COLD_START_TIMEOUT_SEC", 300)),
            upstream_header_timeout_ms: AtomicU64::new(env_timeout_ms(
                "UPSTREAM_HEADER_TIMEOUT_SEC",
                600,
            )),
            upstream_stream_idle_timeout_ms: AtomicU64::new(env_timeout_ms(
                "UPSTREAM_STREAM_IDLE_TIMEOUT_SEC",
                300,
            )),
            slots: DashMap::new(),
            pending_joins: DashMap::new(),
            reconcile_lock: Mutex::new(()),
            tunnels: TunnelRegistry::new(),
        });

        let startup_ref = Arc::clone(&coord);
        tokio::spawn(async move {
            if let Err(err) = startup_ref.reconcile_persisted_leases().await {
                debug!(
                    error = %err,
                    "initial worker_leases startup reconciliation skipped or failed"
                );
            }
        });

        let reaper_ref = Arc::clone(&coord);
        tokio::spawn(async move {
            reaper_ref.run_idle_reaper_loop().await;
        });

        coord
    }

    pub fn verify_cluster_token(&self, provided: Option<&str>) -> bool {
        match self.cluster_token.as_deref() {
            Some(expected) => provided == Some(expected),
            None => true,
        }
    }

    pub fn cold_start_timeout(&self) -> Duration {
        Duration::from_millis(self.cold_start_timeout_ms.load(Ordering::Relaxed))
    }

    pub fn upstream_header_timeout(&self) -> Duration {
        Duration::from_millis(self.upstream_header_timeout_ms.load(Ordering::Relaxed))
    }

    pub fn upstream_stream_idle_timeout(&self) -> Duration {
        Duration::from_millis(self.upstream_stream_idle_timeout_ms.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub fn set_upstream_timeouts_for_test(
        &self,
        header_timeout: Duration,
        stream_idle_timeout: Duration,
    ) {
        let header_ms = (header_timeout.as_millis() as u64).max(1);
        let idle_ms = (stream_idle_timeout.as_millis() as u64).max(1);
        self.upstream_header_timeout_ms
            .store(header_ms, Ordering::Relaxed);
        self.upstream_stream_idle_timeout_ms
            .store(idle_ms, Ordering::Relaxed);
        self.tunnels.set_upstream_header_timeout_ms(header_ms);
    }

    #[cfg(test)]
    pub fn seed_pending_join_for_test(
        &self,
        join_token: String,
        bootstrap: WorkerBootstrapPayload,
    ) {
        self.pending_joins.insert(
            join_token,
            PendingJoin {
                target_provider: None,
                provider_record: ProviderRecord {
                    id: "test-prov".to_string(),
                    name: "Test".to_string(),
                    kind: ProviderKind::Runpod,
                    endpoint_url: None,
                    region: "us-east-1".to_string(),
                    credentials: None,
                    s3_endpoint_url: None,
                },
                max_concurrent: 4,
                idle_timeout_sec: 600,
                bootstrap,
                cancel_watchdog: Arc::new(Notify::new()),
                spawn_correlation: Arc::new(SpawnCorrelation::default()),
            },
        );
    }

    fn slot_for(&self, model_id: &str) -> Arc<Mutex<ModelSlot>> {
        self.slots
            .entry(model_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(ModelSlot::default())))
            .value()
            .clone()
    }

    #[cfg(test)]
    pub async fn has_warm_worker(&self, model_id: &str) -> bool {
        self.has_warm_worker_for_target(model_id, None).await
    }

    pub async fn has_warm_worker_for_target(
        &self,
        model_id: &str,
        target_provider: Option<&str>,
    ) -> bool {
        let slot = self.slot_for(model_id);
        let guard = slot.lock().await;
        !guard.matching_workers(target_provider).is_empty()
    }

    pub fn lookup_bootstrap(&self, join_token: &str) -> Option<WorkerBootstrapPayload> {
        self.pending_joins
            .get(join_token)
            .map(|p| p.bootstrap.clone())
    }

    async fn persist_worker_lease(&self, worker: &WarmWorker) {
        if worker.provider_record.kind == ProviderKind::RemoteNode {
            return;
        }
        let body = json!({
            "workerId": worker.worker_id,
            "deploymentId": worker.deployment_id,
            "modelId": worker.model_id,
            "providerId": worker.provider_record.id,
            "providerInstanceId": worker.provider_instance_id(),
            "inferenceBaseUrl": worker.inference_base_url,
            "engine": worker.engine.as_ref().map(EngineKind::as_str),
            "idleTimeoutSec": worker.idle_timeout_sec.max(1),
        });
        let res = self
            .http
            .post(format!("{}/internal/leases", self.control_plane_url))
            .header("x-internal-secret", &self.internal_secret)
            .timeout(Duration::from_secs(5))
            .json(&body)
            .send()
            .await;

        match res {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                warn!(
                    worker_id = %worker.worker_id,
                    status = %resp.status(),
                    "control plane rejected worker lease persistence"
                );
            }
            Err(err) => {
                warn!(
                    worker_id = %worker.worker_id,
                    error = %err,
                    "failed persisting worker lease to control plane"
                );
            }
        }
    }

    async fn delete_worker_lease(&self, worker_id: &str) {
        let res = self
            .http
            .delete(format!(
                "{}/internal/leases/{}",
                self.control_plane_url, worker_id
            ))
            .header("x-internal-secret", &self.internal_secret)
            .timeout(Duration::from_secs(5))
            .send()
            .await;

        if let Err(err) = res {
            warn!(
                worker_id = %worker_id,
                error = %err,
                "failed deleting worker lease from control plane"
            );
        }
    }

    /// Reconciles persisted `worker_leases` from the Control Plane on Gateway startup:
    /// - Re-adopts direct HTTP(S) workers whose `/health` endpoint returns 2xx.
    /// - Invokes `ComputeProvider::terminate` and deletes stale lease records for unreachable or orphaned cloud workers.
    pub async fn reconcile_persisted_leases(&self) -> Result<ReconcileSummary> {
        let _reconcile_guard = self.reconcile_lock.lock().await;

        let parsed: LeasesListResponse = self
            .http
            .get(format!("{}/internal/leases", self.control_plane_url))
            .header("x-internal-secret", &self.internal_secret)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .context("failed fetching persisted worker_leases from Control Plane")?
            .error_for_status()
            .context("Control Plane returned error on GET /internal/leases")?
            .json()
            .await?;

        let mut summary = ReconcileSummary::default();

        for lease in parsed.leases {
            let is_direct_http = lease.inference_base_url.starts_with("http://")
                || lease.inference_base_url.starts_with("https://");

            let is_healthy = if is_direct_http {
                let health_url =
                    format!("{}/health", lease.inference_base_url.trim_end_matches('/'));
                match self
                    .http
                    .get(&health_url)
                    .timeout(Duration::from_secs(3))
                    .send()
                    .await
                {
                    Ok(resp) => resp.status().is_success(),
                    Err(_) => false,
                }
            } else {
                false
            };

            if is_healthy && let Some(provider_record) = lease.provider.clone() {
                let default_topo = self.fetch_deployment_topology(&lease.model_id, None).await;
                let targeted_topo = self
                    .fetch_deployment_topology(&lease.model_id, Some(&lease.provider_id))
                    .await;

                let default_primary_id = default_topo.as_ref().ok().map(|t| t.provider.id.clone());
                let (max_replicas, max_concurrent) =
                    match targeted_topo.as_ref().or(default_topo.as_ref()) {
                        Ok(topo) => (
                            topo.deployment.max_replicas.max(1) as usize,
                            topo.deployment.max_concurrent_per_worker.max(1) as usize,
                        ),
                        Err(_) => (1, 4),
                    };

                let is_default_eligible = default_topo
                    .as_ref()
                    .map(|t| {
                        t.provider.id == lease.provider_id
                            || t.fallback_providers
                                .iter()
                                .any(|fp| fp.id == lease.provider_id)
                    })
                    .unwrap_or(true);
                let explicit_target = if is_default_eligible {
                    None
                } else {
                    Some(lease.provider_id.clone())
                };

                let idle_override = std::env::var("IDLE_TIMEOUT_OVERRIDE_SEC")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(lease.idle_timeout_sec);

                let slot = self.slot_for(&lease.model_id);
                let mut guard = slot.lock().await;
                if let Some(def_id) = default_primary_id {
                    guard.default_primary_provider_id = Some(def_id);
                }
                {
                    let ts = guard.target_state_mut(&explicit_target);
                    ts.max_replicas = ts.max_replicas.max(max_replicas);
                }

                let resolved_engine = lease.engine.or_else(|| {
                    targeted_topo
                        .as_ref()
                        .or(default_topo.as_ref())
                        .ok()
                        .map(|topo| topo.model.engine.clone())
                });

                if !guard.workers.iter().any(|w| w.worker_id == lease.worker_id) {
                    info!(
                        worker_id = %lease.worker_id,
                        instance_id = %lease.provider_instance_id,
                        model_id = %lease.model_id,
                        "re-adopted reachable warm worker from persisted lease"
                    );
                    guard.workers.push(Arc::new(WarmWorker {
                        worker_id: lease.worker_id,
                        provider_instance_id: std::sync::RwLock::new(lease.provider_instance_id),
                        deployment_id: lease.deployment_id.unwrap_or_default(),
                        model_id: lease.model_id,
                        inference_base_url: lease.inference_base_url,
                        engine: resolved_engine,
                        provider_record,
                        explicit_target,
                        max_concurrent,
                        idle_timeout_sec: idle_override,
                        in_flight: AtomicUsize::new(0),
                        last_active_ms: AtomicU64::new(now_epoch_ms()),
                    }));
                    summary.readopted += 1;
                }
                continue;
            }

            // Unreachable endpoint, disconnected tunnel lease from prior Gateway process, or missing provider record:
            // terminate any underlying cloud instance before deleting the lease row.
            info!(
                worker_id = %lease.worker_id,
                instance_id = %lease.provider_instance_id,
                model_id = %lease.model_id,
                "terminating unreachable or orphaned cloud worker lease"
            );

            let mut can_delete_lease = true;
            if let Some(provider_rec) = lease.provider
                && provider_rec.kind != ProviderKind::RemoteNode
            {
                match build_provider_from_record(&provider_rec).await {
                    Ok(provider) => {
                        let handle = InstanceHandle {
                            provider_kind: provider_rec.kind,
                            instance_id: lease.provider_instance_id.clone(),
                        };
                        if let Err(err) = provider.terminate(&handle).await {
                            warn!(
                                worker_id = %lease.worker_id,
                                instance_id = %lease.provider_instance_id,
                                error = %err,
                                "failed terminating orphaned cloud worker during startup reconciliation"
                            );
                            can_delete_lease = false;
                        }
                    }
                    Err(err) => {
                        warn!(
                            worker_id = %lease.worker_id,
                            error = %err,
                            "failed building provider driver during startup reconciliation"
                        );
                        can_delete_lease = false;
                    }
                }
            }

            if can_delete_lease {
                self.delete_worker_lease(&lease.worker_id).await;
                summary.terminated += 1;
            }
        }

        Ok(summary)
    }

    pub async fn register_node(&self, req: NodeRegistrationRequest) -> Result<bool> {
        let Some((_, pending)) = self.pending_joins.remove(&req.join_token) else {
            warn!(worker_id = %req.worker_id, "rejected node registration with unknown join_token");
            return Ok(false);
        };
        pending.cancel_watchdog.notify_one();

        let target_key = pending.target_provider.clone();
        let worker = {
            let mut corr = pending
                .spawn_correlation
                .state
                .lock()
                .expect("spawn_correlation lock");
            let effective_instance_id = corr
                .spawned_instance_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| req.provider_instance_id.clone());
            let wrk = Arc::new(WarmWorker {
                worker_id: req.worker_id,
                provider_instance_id: std::sync::RwLock::new(effective_instance_id),
                deployment_id: req.deployment_id,
                model_id: req.model_id.clone(),
                inference_base_url: req.inference_base_url,
                engine: Some(pending.bootstrap.engine),
                provider_record: pending.provider_record,
                explicit_target: pending.target_provider,
                max_concurrent: pending.max_concurrent,
                idle_timeout_sec: pending.idle_timeout_sec,
                in_flight: AtomicUsize::new(0),
                last_active_ms: AtomicU64::new(now_epoch_ms()),
            });
            corr.registered_worker = Some(Arc::clone(&wrk));
            wrk
        };

        self.persist_worker_lease(&worker).await;

        let slot = self.slot_for(&req.model_id);
        let mut guard = slot.lock().await;
        guard.workers.push(worker);
        {
            let ts = guard.target_state_mut(&target_key);
            ts.provisioning_count = ts.provisioning_count.saturating_sub(1);
            ts.last_provision_error = None;
        }
        guard.notify.notify_waiters();
        Ok(true)
    }

    pub async fn heartbeat(&self, model_id: &str, worker_id: &str) {
        let slot = self.slot_for(model_id);
        let guard = slot.lock().await;
        if let Some(_w) = guard.workers.iter().find(|w| w.worker_id == worker_id) {
            // Note: heartbeats intentionally do NOT reset `last_active_ms`; only real inference traffic keeps the GPU warm!
        }
    }

    pub async fn evict_worker_by_id(&self, worker_id: &str) {
        let keys: Vec<String> = self.slots.iter().map(|e| e.key().clone()).collect();
        for key in keys {
            let slot = self.slot_for(&key);
            let mut guard = slot.lock().await;
            guard.workers.retain(|w| w.worker_id != worker_id);
        }
    }

    pub async fn fleet_snapshot(&self) -> Vec<FleetWorkerSnapshot> {
        let mut out = Vec::new();
        let now = now_epoch_ms();
        let keys: Vec<String> = self.slots.iter().map(|e| e.key().clone()).collect();
        for key in keys {
            let slot = self.slot_for(&key);
            let guard = slot.lock().await;
            for w in &guard.workers {
                let last = w.last_active_ms.load(Ordering::SeqCst);
                out.push(FleetWorkerSnapshot {
                    worker_id: w.worker_id.clone(),
                    provider_id: w.provider_record.id.clone(),
                    provider_kind: w.provider_record.kind.clone(),
                    provider_instance_id: w.provider_instance_id(),
                    model_id: w.model_id.clone(),
                    inference_base_url: w.inference_base_url.clone(),
                    in_flight: w.in_flight.load(Ordering::SeqCst),
                    max_concurrent: w.max_concurrent,
                    idle_ms: now.saturating_sub(last),
                    idle_timeout_sec: w.idle_timeout_sec,
                });
            }
        }
        out
    }

    #[cfg(test)]
    pub async fn acquire_worker(
        self: &Arc<Self>,
        model_id: &str,
        prefix_hash: u64,
    ) -> Result<ActiveWorkerLease> {
        self.acquire_worker_for_target(model_id, None, prefix_hash)
            .await
    }

    /// Acquires a warm worker matching `(model_id, target_provider)` using sticky prefix hashing among
    /// unsaturated replicas, scales `0 -> 1` on cold start, and scales out `1 -> maxReplicas` in the
    /// background when all matching warm workers reach `maxConcurrentPerWorker`.
    pub async fn acquire_worker_for_target(
        self: &Arc<Self>,
        model_id: &str,
        target_provider: Option<&str>,
        prefix_hash: u64,
    ) -> Result<ActiveWorkerLease> {
        let started = Instant::now();
        let timeout = self.cold_start_timeout();
        let target_key = target_provider.map(str::to_string);
        let target_label = match target_provider {
            Some(p) => format!("{model_id}@{p}"),
            None => model_id.to_string(),
        };

        loop {
            let slot = self.slot_for(model_id);
            let mut guard = slot.lock().await;
            let matching = guard.matching_workers(target_provider);

            if !matching.is_empty() {
                // 1. Prefer sticky prefix-matched worker if it has available concurrency capacity
                //    (when default routing has a known primary provider, prefer unsaturated primary replicas first).
                let preferred_pool: Vec<Arc<WarmWorker>> = if target_provider.is_none()
                    && let Some(ref def_prov) = guard.default_primary_provider_id
                {
                    let prim_unsat: Vec<Arc<WarmWorker>> = matching
                        .iter()
                        .filter(|w| {
                            &w.provider_record.id == def_prov
                                && w.in_flight.load(Ordering::SeqCst) < w.max_concurrent
                        })
                        .cloned()
                        .collect();
                    if !prim_unsat.is_empty() {
                        prim_unsat
                    } else {
                        matching
                            .iter()
                            .filter(|w| w.in_flight.load(Ordering::SeqCst) < w.max_concurrent)
                            .cloned()
                            .collect()
                    }
                } else {
                    matching
                        .iter()
                        .filter(|w| w.in_flight.load(Ordering::SeqCst) < w.max_concurrent)
                        .cloned()
                        .collect()
                };

                if !preferred_pool.is_empty() {
                    let chosen =
                        Arc::clone(&preferred_pool[(prefix_hash as usize) % preferred_pool.len()]);
                    chosen.in_flight.fetch_add(1, Ordering::SeqCst);
                    chosen.mark_active();
                    return Ok(ActiveWorkerLease {
                        worker: chosen,
                        cold_start_ms: started.elapsed().as_millis() as u64,
                    });
                }

                // 2. All matching warm workers are at >= max_concurrent: trigger scale-out up to max_replicas,
                // while routing this request to the least-loaded matching warm worker without stalling on cloud boot.
                let ts = guard.target_state_mut(&target_key);
                if matching.len() + ts.provisioning_count < ts.max_replicas {
                    ts.provisioning_count += 1;
                    ts.last_provision_error = None;
                    let this = Arc::clone(self);
                    let model_owned = model_id.to_string();
                    let target_owned = target_key.clone();
                    tokio::spawn(async move {
                        if let Err(err) = this
                            .provision_replica(&model_owned, target_owned.as_deref())
                            .await
                        {
                            warn!(
                                model_id = %model_owned,
                                target_provider = ?target_owned,
                                error = %err,
                                "background scale-out replica provisioning failed"
                            );
                            let slot = this.slot_for(&model_owned);
                            let mut g = slot.lock().await;
                            let ts = g.target_state_mut(&target_owned);
                            ts.provisioning_count = ts.provisioning_count.saturating_sub(1);
                            ts.last_provision_error = Some(err.to_string());
                            g.notify.notify_waiters();
                        }
                    });
                }

                let least_loaded = matching
                    .iter()
                    .min_by_key(|w| w.in_flight.load(Ordering::SeqCst))
                    .expect("matching workers non-empty")
                    .clone();
                least_loaded.in_flight.fetch_add(1, Ordering::SeqCst);
                least_loaded.mark_active();
                return Ok(ActiveWorkerLease {
                    worker: least_loaded,
                    cold_start_ms: started.elapsed().as_millis() as u64,
                });
            }

            // Cold start (0 matching warm workers): trigger single-flight 0 -> 1 provisioning if none in progress.
            let ts = guard.target_state_mut(&target_key);
            if ts.provisioning_count == 0 {
                ts.provisioning_count = 1;
                ts.last_provision_error = None;
                let this = Arc::clone(self);
                let model_owned = model_id.to_string();
                let target_owned = target_key.clone();
                tokio::spawn(async move {
                    if let Err(err) = this
                        .provision_replica(&model_owned, target_owned.as_deref())
                        .await
                    {
                        warn!(
                            model_id = %model_owned,
                            target_provider = ?target_owned,
                            error = %err,
                            "cold-start provisioning failed across all configured providers"
                        );
                        let slot = this.slot_for(&model_owned);
                        let mut g = slot.lock().await;
                        let ts = g.target_state_mut(&target_owned);
                        ts.provisioning_count = ts.provisioning_count.saturating_sub(1);
                        ts.last_provision_error = Some(err.to_string());
                        g.notify.notify_waiters();
                    }
                });
            }

            let notify = Arc::clone(&guard.notify);
            let notified = notify.notified();
            tokio::pin!(notified);
            // Register waiter before releasing the slot mutex so a fast wakeup cannot be missed.
            notified.as_mut().enable();
            drop(guard);

            let remaining = timeout.checked_sub(started.elapsed()).ok_or_else(|| {
                anyhow!("timed out waiting for cold-start GPU worker for '{target_label}'")
            })?;

            tokio::time::timeout(remaining, notified)
                .await
                .map_err(|_| anyhow!("cold-start wait exceeded timeout for '{target_label}'"))?;

            {
                let mut guard = slot.lock().await;
                let matching_now = guard.matching_workers(target_provider);
                let ts = guard.target_state_mut(&target_key);
                if matching_now.is_empty() && ts.provisioning_count == 0 {
                    let detail = ts
                        .last_provision_error
                        .as_deref()
                        .unwrap_or("unknown provisioning error");
                    return Err(anyhow!(
                        "failed provisioning GPU worker for '{target_label}': {detail}"
                    ));
                }
            }
        }
    }

    async fn fetch_deployment_topology(
        &self,
        model_id: &str,
        target_provider: Option<&str>,
    ) -> Result<ResolvedDeploymentTopology> {
        let mut req = self
            .http
            .get(format!(
                "{}/internal/deployments/{}",
                self.control_plane_url, model_id
            ))
            .header("x-internal-secret", &self.internal_secret);

        if let Some(prov) = target_provider {
            req = req.query(&[("providerId", prov)]);
        }

        req.send()
            .await
            .context("failed querying Control Plane for deployment topology")?
            .error_for_status()
            .with_context(|| match target_provider {
                Some(prov) => {
                    format!("unknown or unconfigured model '{model_id}' on provider '{prov}'")
                }
                None => format!("unknown or unconfigured model '{model_id}'"),
            })?
            .json()
            .await
            .context("failed decoding deployment topology response")
    }

    async fn provision_replica(
        self: &Arc<Self>,
        model_id: &str,
        target_provider: Option<&str>,
    ) -> Result<()> {
        info!(
            model_id = %model_id,
            target_provider = ?target_provider,
            "fetching deployment topology & provisioning GPU replica"
        );
        let topo = self
            .fetch_deployment_topology(model_id, target_provider)
            .await?;

        let target_key = target_provider.map(str::to_string);
        let max_replicas = topo.deployment.max_replicas.max(1) as usize;
        let max_concurrent = topo.deployment.max_concurrent_per_worker.max(1) as usize;
        let idle_override = std::env::var("IDLE_TIMEOUT_OVERRIDE_SEC")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(topo.deployment.idle_timeout_sec);

        {
            let slot = self.slot_for(&topo.model.id);
            let mut guard = slot.lock().await;
            if target_provider.is_none() {
                let had_default_primary = guard.default_primary_provider_id.is_some();
                guard.default_primary_provider_id = Some(topo.provider.id.clone());
                // If an explicit `model@primaryProvider` request already woke the default primary worker
                // before `default_primary_provider_id` was known, reuse it without spawning a duplicate.
                if !had_default_primary && !guard.matching_workers(None).is_empty() {
                    let ts = guard.target_state_mut(&None);
                    ts.max_replicas = max_replicas;
                    ts.provisioning_count = ts.provisioning_count.saturating_sub(1);
                    ts.last_provision_error = None;
                    guard.notify.notify_waiters();
                    return Ok(());
                }
            }
            let ts = guard.target_state_mut(&target_key);
            ts.max_replicas = max_replicas;
        }

        // Build deduplicated ordered candidate chain, preferring any configured `remote-node`
        // standby pool first before failing over across cloud providers in exact configured order.
        let mut all_providers = Vec::with_capacity(1 + topo.fallback_providers.len());
        let mut seen_ids = HashSet::new();
        for p in std::iter::once(topo.provider).chain(topo.fallback_providers) {
            if seen_ids.insert(p.id.clone()) {
                all_providers.push(p);
            }
        }

        let mut ordered_candidates: Vec<ProviderRecord> = all_providers
            .iter()
            .filter(|p| p.kind == ProviderKind::RemoteNode)
            .cloned()
            .collect();
        ordered_candidates.extend(
            all_providers
                .iter()
                .filter(|p| p.kind != ProviderKind::RemoteNode)
                .cloned(),
        );

        let s3_fallback_provider = all_providers.iter().find(|p| {
            p.s3_endpoint_url.is_some()
                || p.credentials
                    .as_ref()
                    .and_then(|c| c.s3_endpoint_url.as_ref())
                    .is_some()
                || p.credentials
                    .as_ref()
                    .and_then(|c| c.s3_access_key_id.as_ref())
                    .is_some()
                || (p.kind == ProviderKind::AwsEc2 && p.endpoint_url.is_some())
        });

        let mut attempt_errors: Vec<String> = Vec::new();

        for candidate in ordered_candidates {
            let cand_creds = candidate.credentials.as_ref();
            let fb_creds = s3_fallback_provider.and_then(|p| p.credentials.as_ref());

            let s3_endpoint = std::env::var("S3_ENDPOINT_URL")
                .ok()
                .or_else(|| candidate.s3_endpoint_url.clone())
                .or_else(|| cand_creds.and_then(|c| c.s3_endpoint_url.clone()))
                .or_else(|| {
                    if candidate.kind == ProviderKind::AwsEc2 {
                        candidate.endpoint_url.clone()
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    s3_fallback_provider.and_then(|p| {
                        p.s3_endpoint_url
                            .clone()
                            .or_else(|| fb_creds.and_then(|c| c.s3_endpoint_url.clone()))
                            .or_else(|| {
                                if p.kind == ProviderKind::AwsEc2 {
                                    p.endpoint_url.clone()
                                } else {
                                    None
                                }
                            })
                    })
                });

            let s3_region = cand_creds
                .and_then(|c| c.s3_region.clone())
                .or_else(|| {
                    if candidate.kind != ProviderKind::RemoteNode {
                        Some(candidate.region.clone())
                    } else {
                        None
                    }
                })
                .or_else(|| fb_creds.and_then(|c| c.s3_region.clone()))
                .or_else(|| s3_fallback_provider.map(|p| p.region.clone()))
                .unwrap_or_else(|| candidate.region.clone());

            let s3_access_key_id = cand_creds
                .and_then(|c| c.s3_access_key_id.clone())
                .or_else(|| fb_creds.and_then(|c| c.s3_access_key_id.clone()));
            let s3_secret_access_key = cand_creds
                .and_then(|c| c.s3_secret_access_key.clone())
                .or_else(|| fb_creds.and_then(|c| c.s3_secret_access_key.clone()));

            let join_token = Uuid::new_v4().to_string();
            let bootstrap = WorkerBootstrapPayload {
                deployment_id: topo.deployment.id.clone(),
                model_id: topo.model.id.clone(),
                s3_uri: topo.model.s3_uri.clone(),
                s3_endpoint_url: s3_endpoint,
                s3_region,
                s3_access_key_id,
                s3_secret_access_key,
                engine: topo.model.engine.clone(),
                vram_required_mb: topo.model.vram_required_mb,
                engine_config: topo.model.engine_config.clone(),
                lora_adapters: topo.lora_adapters.clone(),
                gang: None,
                gateway_control_url: self.gateway_control_url.clone(),
                join_token: join_token.clone(),
                cluster_token: self.cluster_token.clone(),
            };

            if candidate.kind == ProviderKind::RemoteNode {
                match self
                    .tunnels
                    .claim_and_spawn_standby(&candidate, topo.model.vram_required_mb, bootstrap)
                    .await
                {
                    Ok(Some((node_id, worker_id))) => {
                        let slot = self.slot_for(&topo.model.id);
                        let mut guard = slot.lock().await;
                        // An engine may have stopped again already. A worker that ends is taken out of the
                        // slot under this lock, so checking here means that it cannot be added afterwards.
                        if !self.tunnels.has_standby_worker(&worker_id) {
                            let msg = format!(
                                "provider '{}' (remote-node) standby wake failed: \
                                 an engine stopped right after its start",
                                candidate.id
                            );
                            warn!(model_id = %topo.model.id, "{}", msg);
                            attempt_errors.push(msg);
                            continue;
                        }
                        guard.workers.push(Arc::new(WarmWorker {
                            worker_id: worker_id.clone(),
                            provider_instance_id: std::sync::RwLock::new(node_id),
                            deployment_id: topo.deployment.id,
                            model_id: topo.model.id.clone(),
                            inference_base_url: format!("tunnel://{worker_id}"),
                            engine: Some(topo.model.engine),
                            provider_record: candidate,
                            explicit_target: target_key.clone(),
                            max_concurrent,
                            idle_timeout_sec: idle_override,
                            in_flight: AtomicUsize::new(0),
                            last_active_ms: AtomicU64::new(now_epoch_ms()),
                        }));
                        {
                            let ts = guard.target_state_mut(&target_key);
                            ts.provisioning_count = ts.provisioning_count.saturating_sub(1);
                            ts.last_provision_error = None;
                        }
                        guard.notify.notify_waiters();
                        return Ok(());
                    }
                    Ok(None) => {
                        let msg = format!(
                            "provider '{}' (remote-node): no connected idle standby node with >= {} MiB VRAM",
                            candidate.id, topo.model.vram_required_mb
                        );
                        info!(model_id = %topo.model.id, "{}", msg);
                        attempt_errors.push(msg);
                        continue;
                    }
                    Err(err) => {
                        let msg = format!(
                            "provider '{}' (remote-node) standby wake failed: {err}",
                            candidate.id
                        );
                        warn!(model_id = %topo.model.id, "{}", msg);
                        attempt_errors.push(msg);
                        continue;
                    }
                }
            }

            let provider = match build_provider_from_record(&candidate).await {
                Ok(p) => p,
                Err(err) => {
                    let msg = format!(
                        "provider '{}' ({:?}) client init failed: {err}",
                        candidate.id, candidate.kind
                    );
                    warn!(model_id = %topo.model.id, "{}", msg);
                    attempt_errors.push(msg);
                    continue;
                }
            };

            let cancel_watchdog = Arc::new(Notify::new());
            let spawn_correlation = Arc::new(SpawnCorrelation::default());
            self.pending_joins.insert(
                join_token.clone(),
                PendingJoin {
                    target_provider: target_key.clone(),
                    provider_record: candidate.clone(),
                    max_concurrent,
                    idle_timeout_sec: idle_override,
                    bootstrap: bootstrap.clone(),
                    cancel_watchdog: Arc::clone(&cancel_watchdog),
                    spawn_correlation: Arc::clone(&spawn_correlation),
                },
            );

            match provider
                .spawn(&SpawnWorkerRequest {
                    instance_type: topo.deployment.instance_type.clone(),
                    vram_required_mb: topo.model.vram_required_mb,
                    container_image: self.worker_image.clone(),
                    bootstrap,
                })
                .await
            {
                Ok(handle) => {
                    info!(
                        model_id = %topo.model.id,
                        provider_id = %candidate.id,
                        instance_id = %handle.instance_id,
                        "spawned cloud GPU replica; awaiting worker registration"
                    );
                    let early_registered = {
                        let mut corr = spawn_correlation
                            .state
                            .lock()
                            .expect("spawn_correlation lock");
                        corr.spawned_instance_id = Some(handle.instance_id.clone());
                        corr.registered_worker.clone()
                    };
                    if let Some(worker) = early_registered {
                        if !handle.instance_id.trim().is_empty()
                            && worker.provider_instance_id() != handle.instance_id
                        {
                            worker.set_provider_instance_id(handle.instance_id.clone());
                            self.persist_worker_lease(&worker).await;
                        }
                        return Ok(());
                    }

                    let watchdog_coord = Arc::clone(self);
                    let watchdog_join_token = join_token;
                    let watchdog_model_id = topo.model.id.clone();
                    let watchdog_target_key = target_key;
                    let watchdog_provider_rec = candidate;
                    let join_timeout = std::env::var("WORKER_JOIN_TIMEOUT_SEC")
                        .ok()
                        .and_then(|v| v.parse::<u64>().ok())
                        .map(Duration::from_secs)
                        .unwrap_or_else(|| Duration::from_secs(180));

                    tokio::spawn(async move {
                        tokio::select! {
                            _ = cancel_watchdog.notified() => return,
                            _ = tokio::time::sleep(join_timeout) => {}
                        }
                        if watchdog_coord
                            .pending_joins
                            .remove(&watchdog_join_token)
                            .is_some()
                        {
                            warn!(
                                model_id = %watchdog_model_id,
                                instance_id = %handle.instance_id,
                                "spawned cloud worker timed out before registering; terminating instance"
                            );
                            {
                                let slot = watchdog_coord.slot_for(&watchdog_model_id);
                                let mut g = slot.lock().await;
                                let ts = g.target_state_mut(&watchdog_target_key);
                                ts.provisioning_count = ts.provisioning_count.saturating_sub(1);
                                ts.last_provision_error = Some(format!(
                                    "spawned worker '{}' timed out before registering",
                                    handle.instance_id
                                ));
                                g.notify.notify_waiters();
                            }
                            if let Ok(prov) =
                                build_provider_from_record(&watchdog_provider_rec).await
                            {
                                let _ = prov.terminate(&handle).await;
                            }
                        }
                    });

                    return Ok(());
                }
                Err(err) => {
                    self.pending_joins.remove(&join_token);
                    let msg = format!(
                        "provider '{}' ({:?}) spawn failed: {err}",
                        candidate.id, candidate.kind
                    );
                    warn!(model_id = %topo.model.id, "{}", msg);
                    attempt_errors.push(msg);
                    continue;
                }
            }
        }

        Err(anyhow!(
            "all candidate providers failed: {}",
            attempt_errors.join("; ")
        ))
    }

    async fn run_idle_reaper_loop(&self) {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        loop {
            ticker.tick().await;
            let now = now_epoch_ms();
            let model_keys: Vec<String> = self.slots.iter().map(|e| e.key().clone()).collect();

            for model_id in model_keys {
                let slot = self.slot_for(&model_id);
                let mut to_terminate: Vec<Arc<WarmWorker>> = Vec::new();
                {
                    let mut guard = slot.lock().await;
                    let mut keep = Vec::with_capacity(guard.workers.len());
                    for w in guard.workers.drain(..) {
                        let active = w.in_flight.load(Ordering::SeqCst);
                        let idle_ms = now.saturating_sub(w.last_active_ms.load(Ordering::SeqCst));
                        if active == 0 && idle_ms >= w.idle_timeout_sec * 1000 {
                            to_terminate.push(w);
                        } else {
                            keep.push(w);
                        }
                    }
                    guard.workers = keep;
                }

                for expired in to_terminate {
                    let expired_instance_id = expired.provider_instance_id();
                    info!(
                        worker_id = %expired.worker_id,
                        instance_id = %expired_instance_id,
                        model_id = %expired.model_id,
                        idle_timeout_sec = expired.idle_timeout_sec,
                        "idle TTL reached -> scaling worker down to zero"
                    );
                    if expired.provider_record.kind == ProviderKind::RemoteNode {
                        if let Err(err) = self.tunnels.stop_standby_worker(&expired.worker_id).await
                        {
                            warn!(
                                worker_id = %expired.worker_id,
                                error = %err,
                                "failed stopping standby tunnel worker"
                            );
                        }
                        continue;
                    }
                    match build_provider_from_record(&expired.provider_record).await {
                        Ok(provider) => {
                            let handle = InstanceHandle {
                                provider_kind: expired.provider_record.kind.clone(),
                                instance_id: expired_instance_id.clone(),
                            };
                            match provider.terminate(&handle).await {
                                Ok(()) => {
                                    self.delete_worker_lease(&expired.worker_id).await;
                                }
                                Err(err) => {
                                    warn!(
                                        instance_id = %expired_instance_id,
                                        error = %err,
                                        "provider termination call failed during scale-to-zero"
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "failed building provider client for termination");
                        }
                    }
                }
            }
        }
    }
}

/// Computes a fast deterministic 64-bit hash of the conversation prefix (`tools` + top-level `system` +
/// any leading `"system"` / `"developer"` role messages + the first non-system message) so multi-turn
/// coding sessions stick to the same warm KV-cache replica from Turn 1 onward across OpenAI and Anthropic formats.
pub fn compute_prefix_hash(payload: &serde_json::Value) -> u64 {
    let mut hasher = Sha256::new();
    if let Some(tools) = payload.get("tools")
        && let Ok(bytes) = serde_json::to_vec(tools)
    {
        hasher.update(&bytes);
    }
    if let Some(system) = payload.get("system")
        && let Ok(bytes) = serde_json::to_vec(system)
    {
        hasher.update(&bytes);
    }
    if let Some(msgs) = payload.get("messages").and_then(|m| m.as_array()) {
        for msg in msgs {
            if let Ok(bytes) = serde_json::to_vec(msg) {
                hasher.update(&bytes);
            }
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
            if !matches!(role, "system" | "developer") {
                break;
            }
        }
    }
    let digest = hasher.finalize();
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(arr)
}
