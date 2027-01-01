mod attempts;
mod leases;
mod lookup;
mod machines;

use crate::{control_plane::ControlPlane, tunnel::TunnelRegistry};
use anyhow::{Result, anyhow};
use attempts::{FailedAttempt, for_clients, sentences};
use dashmap::DashMap;
use lookup::shown;
pub use machines::MachineTiming;
use machines::{CloudMachine, FleetMachineSnapshot, MachineState};
use neargpu_protocol::{
    EngineKind, ProviderKind, ProviderRecord, ResolvedDeploymentTopology, WorkerBootstrapPayload,
};
use neargpu_provisioner::{SpawnFailure, SpawnWorkerRequest, build_provider_from_record};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    ops::Deref,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, Notify};
use tracing::{info, warn};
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

/// The worker image that is published with this version of the Gateway.
const DEFAULT_WORKER_IMAGE: &str =
    concat!("ghcr.io/neargpu/worker-cuda:", env!("CARGO_PKG_VERSION"));

/// Reads the value of `WORKER_CONTAINER_IMAGE`: the image that rented machines are started from.
fn worker_image(setting: Option<&str>) -> String {
    match setting.map(str::trim) {
        None | Some("") => DEFAULT_WORKER_IMAGE.to_string(),
        Some(image) => image.to_string(),
    }
}

/// The idle timeout that holds for all workers if there is one, or else what the deployment says.
fn idle_timeout_or(configured_sec: u64) -> u64 {
    std::env::var("IDLE_TIMEOUT_OVERRIDE_SEC")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(configured_sec)
}

/// What a worker runs on.
enum WorkerHost {
    /// One of our own machines, or several as a gang, as the IDs of the nodes separated by commas
    Nodes(String),
    /// A machine that is rented from a provider
    Rented(Arc<CloudMachine>),
}

pub struct WarmWorker {
    pub worker_id: String,
    host: WorkerHost,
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
    fn on_machine(machine: &Arc<CloudMachine>, address: String) -> Self {
        Self {
            worker_id: machine.worker_id.clone(),
            host: WorkerHost::Rented(Arc::clone(machine)),
            deployment_id: machine.deployment_id.clone().unwrap_or_default(),
            model_id: machine.model_id.clone(),
            inference_base_url: address,
            engine: machine.engine.clone(),
            provider_record: machine.provider.clone(),
            explicit_target: machine.explicit_target.clone(),
            max_concurrent: machine.max_concurrent,
            idle_timeout_sec: machine.idle_timeout_sec,
            in_flight: AtomicUsize::new(0),
            last_active_ms: AtomicU64::new(now_epoch_ms()),
        }
    }

    pub fn mark_active(&self) {
        self.last_active_ms.store(now_epoch_ms(), Ordering::SeqCst);
    }

    /// Whether requests can reach the worker.
    fn is_connected(&self) -> bool {
        match &self.host {
            WorkerHost::Nodes(_) => true,
            WorkerHost::Rented(machine) => machine.state() == MachineState::Ready,
        }
    }

    fn is_idle_at(&self, now_ms: u64) -> bool {
        let idle_ms = now_ms.saturating_sub(self.last_active_ms.load(Ordering::SeqCst));
        self.in_flight.load(Ordering::SeqCst) == 0
            && idle_ms >= self.idle_timeout_sec.saturating_mul(1000)
    }

    pub fn provider_instance_id(&self) -> String {
        match &self.host {
            WorkerHost::Nodes(node_ids) => node_ids.clone(),
            // Missing while the provider has not yet answered the create call
            WorkerHost::Rented(machine) => machine.instance_id().unwrap_or_default(),
        }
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

/// What there is to know about the replicas on one provider, or on the default one.
#[derive(Default)]
struct TargetProvisionState {
    provisioning_count: usize,
    /// How many replicas the deployment allows, once the control plane has said it
    max_replicas: Option<usize>,
    /// Why the last start has failed. The requests that wait for a start hold this as well, so that they
    /// get to know it even if nothing else is left of the target.
    error: Arc<OnceLock<String>>,
}

struct ModelSlot {
    workers: Vec<Arc<WarmWorker>>,
    default_primary_provider_id: Option<String>,
    targets: HashMap<Option<String>, TargetProvisionState>,
    /// What has not worked at the last start, even if that start has succeeded in the end
    failed_attempts: Vec<FailedAttempt>,
    notify: Arc<Notify>,
}

impl Default for ModelSlot {
    fn default() -> Self {
        Self {
            workers: Vec::new(),
            default_primary_provider_id: None,
            targets: HashMap::new(),
            failed_attempts: Vec::new(),
            notify: Arc::new(Notify::new()),
        }
    }
}

impl ModelSlot {
    fn target_state_mut(&mut self, target_provider: &Option<String>) -> &mut TargetProvisionState {
        self.targets.entry(target_provider.clone()).or_default()
    }

    /// How many replicas are starting at the moment.
    fn starting(&self, target_provider: &Option<String>) -> usize {
        let target = self.targets.get(target_provider);
        target.map_or(0, |target| target.provisioning_count)
    }

    /// Begins the start of a replica.
    fn begin_provisioning(&mut self, target_provider: &Option<String>) {
        let target = self.target_state_mut(target_provider);
        if target.provisioning_count == 0 {
            target.error = Arc::default();
        }
        target.provisioning_count += 1;
    }

    /// Ends the start of a replica, with a worker or with an error, and tells the waiting requests.
    fn end_provisioning(&mut self, target_provider: &Option<String>, error: Option<String>) {
        let target = self.target_state_mut(target_provider);
        target.provisioning_count = target.provisioning_count.saturating_sub(1);
        if let Some(error) = error {
            let _ = target.error.set(error);
        }
        // A client can make up any number of names, so nothing stays of one that was never found
        if target.provisioning_count == 0 && target.max_replicas.is_none() {
            self.targets.remove(target_provider);
        }
        self.notify.notify_waiters();
    }

    /// Whether nothing would be missing without this slot.
    fn is_empty(&self) -> bool {
        self.workers.is_empty()
            && self.targets.is_empty()
            && self.default_primary_provider_id.is_none()
            && self.failed_attempts.is_empty()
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

type Slots = DashMap<String, Arc<Mutex<ModelSlot>>>;

/// The slot of a model while somebody uses it. The last one to leave an empty slot removes it, because
/// clients can make up any number of names.
struct SlotInUse<'a> {
    slots: &'a Slots,
    model_id: String,
    /// Only missing while this is being dropped
    slot: Option<Arc<Mutex<ModelSlot>>>,
}

impl Deref for SlotInUse<'_> {
    type Target = Mutex<ModelSlot>;

    fn deref(&self) -> &Self::Target {
        self.slot.as_ref().expect("the slot is in use")
    }
}

impl Drop for SlotInUse<'_> {
    fn drop(&mut self) {
        // Comes first. Otherwise, two who leave together could each take the other for one who stays.
        self.slot = None;
        self.slots.remove_if_mut(&self.model_id, |_, slot| {
            Arc::get_mut(slot).is_some_and(|slot| slot.get_mut().is_empty())
        });
    }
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
    pub control_plane: ControlPlane,
    gateway_control_url: String,
    cluster_token: String,
    worker_image: String,
    cold_start_timeout_ms: AtomicU64,
    upstream_header_timeout_ms: AtomicU64,
    upstream_stream_idle_timeout_ms: AtomicU64,
    slots: Slots,
    /// Every rented machine that is not known to be gone, by the ID of its worker
    machines: DashMap<String, Arc<CloudMachine>>,
    timing: MachineTiming,
    /// Whether this gateway has read the leases of an earlier run
    knows_earlier_machines: AtomicBool,
    /// Machines of an earlier run whose leases the gateway could not make use of
    unusable: std::sync::Mutex<Vec<FleetMachineSnapshot>>,
    reconcile_lock: Mutex<()>,
    pub tunnels: Arc<TunnelRegistry>,
}

impl ScaleToZeroCoordinator {
    pub fn new(
        control_plane_url: String,
        internal_secret: String,
        gateway_control_url: String,
        cluster_token: String,
    ) -> Arc<Self> {
        Self::with_timing(
            control_plane_url,
            internal_secret,
            gateway_control_url,
            cluster_token,
            MachineTiming::from_env(),
        )
    }

    pub fn with_timing(
        control_plane_url: String,
        internal_secret: String,
        gateway_control_url: String,
        cluster_token: String,
        timing: MachineTiming,
    ) -> Arc<Self> {
        let coord = Arc::new(Self {
            control_plane: ControlPlane::new(&control_plane_url, internal_secret),
            gateway_control_url,
            cluster_token,
            worker_image: worker_image(std::env::var("WORKER_CONTAINER_IMAGE").ok().as_deref()),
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
            machines: DashMap::new(),
            timing,
            knows_earlier_machines: AtomicBool::new(false),
            unusable: std::sync::Mutex::default(),
            reconcile_lock: Mutex::new(()),
            tunnels: TunnelRegistry::new(),
        });
        tokio::spawn(Arc::clone(&coord).find_earlier_machines());
        tokio::spawn(Arc::clone(&coord).run_idle_reaper_loop());
        coord
    }

    pub fn verify_cluster_token(&self, provided: Option<&str>) -> bool {
        provided == Some(self.cluster_token.as_str())
    }

    pub fn cold_start_timeout(&self) -> Duration {
        Duration::from_millis(self.cold_start_timeout_ms.load(Ordering::Relaxed))
    }

    pub fn upstream_header_timeout(&self) -> Duration {
        Duration::from_millis(self.upstream_header_timeout_ms.load(Ordering::Relaxed))
    }

    /// How long a connected cloud worker may give no sign of life.
    pub fn longest_silence(&self) -> Duration {
        self.timing.silence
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
        let provider = ProviderRecord {
            id: "test-prov".to_string(),
            name: "Test".to_string(),
            kind: ProviderKind::Runpod,
            endpoint_url: None,
            region: "us-east-1".to_string(),
            credentials: None,
            s3_endpoint_url: None,
        };
        let order = SpawnWorkerRequest {
            worker_id: format!("wrk-{}", Uuid::new_v4()),
            instance_type: "gpu".to_string(),
            vram_required_mb: bootstrap.vram_required_mb,
            container_image: self.worker_image.clone(),
            bootstrap: WorkerBootstrapPayload {
                join_token,
                ..bootstrap
            },
        };
        let machine = CloudMachine::new(&order, provider, None, 4, 600);
        self.machines.insert(order.worker_id, machine);
    }

    fn slot_for(&self, model_id: &str) -> SlotInUse<'_> {
        let slot = self
            .slots
            .entry(model_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(ModelSlot::default())))
            .value()
            .clone();
        SlotInUse {
            slots: &self.slots,
            model_id: model_id.to_string(),
            slot: Some(slot),
        }
    }

    /// Every model that the gateway keeps something about, and every provider of it that was asked for by
    /// name.
    #[cfg(test)]
    pub async fn remembered_names(&self) -> Vec<String> {
        let slots: Vec<_> = self
            .slots
            .iter()
            .map(|entry| (entry.key().clone(), Arc::clone(entry.value())))
            .collect();
        let mut names = Vec::new();
        for (model_id, slot) in slots {
            for provider_id in slot.lock().await.targets.keys().flatten() {
                names.push(format!("{model_id}@{provider_id}"));
            }
            names.push(model_id);
        }
        names.sort();
        names
    }

    /// Lets nobody else get at a model that the gateway knows, until this is dropped.
    #[cfg(test)]
    pub async fn hold(&self, model_id: &str) -> impl Sized + use<> {
        let slot = Arc::clone(self.slots.get(model_id).unwrap().value());
        slot.lock_owned().await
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
        let matching = guard.matching_workers(target_provider);
        matching.iter().any(|worker| worker.is_connected())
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
            for w in guard.workers.iter().filter(|w| w.is_connected()) {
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
    /// background when all matching warm workers reach `maxConcurrentPerWorker`. Waits if the only
    /// matching workers have lost their connection and may come back.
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
            let (matching, lost): (Vec<_>, Vec<_>) = guard
                .matching_workers(target_provider)
                .into_iter()
                .partition(|worker| worker.is_connected());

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
                let replicas = matching.len() + lost.len() + guard.starting(&target_key);
                let target = guard.targets.get(&target_key);
                let max_replicas = target.and_then(|target| target.max_replicas).unwrap_or(1);
                if replicas < max_replicas {
                    guard.begin_provisioning(&target_key);
                    self.start_replica(model_id, &target_key, true);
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
            if lost.is_empty() && guard.starting(&target_key) == 0 {
                guard.begin_provisioning(&target_key);
                self.start_replica(model_id, &target_key, false);
            }
            let target = guard.targets.get(&target_key);
            let error = target.map(|target| Arc::clone(&target.error));
            let error = error.unwrap_or_default();

            // A worker that a request waits for is in use, so it does not become idle
            let awaited: Vec<ActiveWorkerLease> = lost
                .into_iter()
                .map(|worker| {
                    worker.in_flight.fetch_add(1, Ordering::SeqCst);
                    ActiveWorkerLease {
                        worker,
                        cold_start_ms: 0,
                    }
                })
                .collect();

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

            // Whoever has waited for a lost worker in vain can still start a new one
            if awaited.is_empty() {
                let guard = slot.lock().await;
                let starting = guard.starting(&target_key);
                if starting == 0 && guard.matching_workers(target_provider).is_empty() {
                    let detail = error
                        .get()
                        .map_or("unknown provisioning error", String::as_str);
                    return Err(anyhow!(
                        "failed provisioning GPU worker for '{target_label}': {detail}"
                    ));
                }
            }
        }
    }

    /// Goes on with the start of a replica on its own, because the request behind it may go away.
    fn start_replica(
        self: &Arc<Self>,
        model_id: &str,
        target_provider: &Option<String>,
        scale_out: bool,
    ) {
        let this = Arc::clone(self);
        let (model_id, target) = (model_id.to_string(), target_provider.clone());
        tokio::spawn(async move {
            let started = this.provision_replica(&model_id, target.as_deref(), scale_out);
            let Err(err) = started.await else {
                return;
            };
            let what = if scale_out {
                "background scale-out replica provisioning failed"
            } else {
                "cold-start provisioning failed across all configured providers"
            };
            warn!(
                model_id = %shown(&model_id),
                target_provider = ?target.as_deref().map(shown),
                error = %format!("{err:#}"),
                "{what}"
            );
            let slot = this.slot_for(&model_id);
            let mut guard = slot.lock().await;
            guard.end_provisioning(&target, Some(err.to_string()));
        });
    }

    /// Starts a worker for a model that has none, or one more next to those that it has (`scale_out`).
    async fn provision_replica(
        self: &Arc<Self>,
        model_id: &str,
        target_provider: Option<&str>,
        scale_out: bool,
    ) -> Result<()> {
        info!(
            model_id = %shown(model_id),
            target_provider = ?target_provider.map(shown),
            "fetching deployment topology & provisioning GPU replica"
        );
        let topo = self
            .fetch_deployment_topology(model_id, target_provider)
            .await?;

        let target_key = target_provider.map(str::to_string);
        let max_replicas = topo.deployment.max_replicas.max(1) as usize;

        {
            let slot = self.slot_for(model_id);
            let mut guard = slot.lock().await;
            guard.target_state_mut(&target_key).max_replicas = Some(max_replicas);
            if target_provider.is_none() {
                let had_default_primary = guard.default_primary_provider_id.is_some();
                guard.default_primary_provider_id = Some(topo.provider.id.clone());
                // If an explicit `model@primaryProvider` request already woke the default primary worker
                // before `default_primary_provider_id` was known, reuse it without spawning a duplicate.
                if !had_default_primary && !guard.matching_workers(None).is_empty() {
                    guard.end_provisioning(&None, None);
                    return Ok(());
                }
            }
        }

        let mut failed = Vec::new();
        let machine = self
            .go_through_providers(topo, target_provider, scale_out, &mut failed)
            .await;
        // Before the waiting requests hear of an error, because it refers the operator to this list. And
        // before the machine can fail too, because then it goes on the same list.
        self.slot_for(model_id).lock().await.failed_attempts = failed.clone();
        if let Some(machine) = machine? {
            tokio::spawn(Arc::clone(self).expect_worker(machine, failed));
        }
        Ok(())
    }

    /// Asks one provider after the other for a worker, until one has started it or nobody needs it any
    /// more. Adds to `failed` what has not worked. Returns the machine if the worker starts on a rented
    /// one, because that worker still has to join.
    async fn go_through_providers(
        self: &Arc<Self>,
        topo: ResolvedDeploymentTopology,
        target_provider: Option<&str>,
        scale_out: bool,
        failed: &mut Vec<FailedAttempt>,
    ) -> Result<Option<Arc<CloudMachine>>> {
        let target_key = target_provider.map(str::to_string);
        let max_replicas = topo.deployment.max_replicas.max(1) as usize;
        let max_concurrent = topo.deployment.max_concurrent_per_worker.max(1) as usize;
        let idle_override = idle_timeout_or(topo.deployment.idle_timeout_sec);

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

        // A name that appears twice is ordered once
        let mut seen_types = HashSet::new();
        let instance_types: Vec<String> = std::iter::once(topo.deployment.instance_type)
            .chain(topo.deployment.fallback_instance_types)
            .filter(|name| seen_types.insert(name.clone()))
            .collect();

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
                join_token: Uuid::new_v4().to_string(),
                worker_id: None,
                idle_timeout_sec: Some(idle_override),
                cluster_token: Some(self.cluster_token.clone()),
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
                            let err = "an engine stopped right after its start";
                            let attempt = FailedAttempt::new(&candidate, None, err);
                            warn!(model_id = %topo.model.id, "{attempt:#}");
                            failed.push(attempt);
                            continue;
                        }
                        guard.workers.push(Arc::new(WarmWorker {
                            worker_id: worker_id.clone(),
                            host: WorkerHost::Nodes(node_id),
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
                        guard.end_provisioning(&target_key, None);
                        return Ok(None);
                    }
                    Ok(None) => {
                        let err = format!(
                            "no connected idle standby node with >= {} MiB VRAM",
                            topo.model.vram_required_mb
                        );
                        let attempt = FailedAttempt::new(&candidate, None, err);
                        info!(model_id = %topo.model.id, "{attempt:#}");
                        failed.push(attempt);
                        continue;
                    }
                    Err(err) => {
                        let attempt = FailedAttempt::new(&candidate, None, err);
                        warn!(model_id = %topo.model.id, "{attempt:#}");
                        failed.push(attempt);
                        continue;
                    }
                }
            }

            if !self.knows_earlier_machines()
                && let Err(err) = self.ensure_earlier_machines_known().await
            {
                let err = err.context(
                    "no cloud machine can start before the machines of an earlier run are known",
                );
                failed.push(FailedAttempt::new(&candidate, None, err));
                break;
            }
            let provider = match build_provider_from_record(&candidate).await {
                Ok(p) => p,
                Err(err) => {
                    let err = err.context("failed building the provider's client");
                    let attempt = FailedAttempt::new(&candidate, None, err);
                    warn!(model_id = %topo.model.id, "{attempt:#}");
                    failed.push(attempt);
                    continue;
                }
            };

            for instance_type in &instance_types {
                {
                    // This start was decided a while ago. Since then, the gateway may have found a machine
                    // of an earlier run, or a worker that another request has started may have joined.
                    let slot = self.slot_for(&topo.model.id);
                    let mut guard = slot.lock().await;
                    let workers = guard.matching_workers(target_provider).len();
                    let starting = guard.starting(&target_key);
                    let most = if scale_out { max_replicas } else { 1 };
                    if workers + starting > most {
                        guard.end_provisioning(&target_key, None);
                        return Ok(None);
                    }
                }

                // Each order has an ID of its own, because the provider takes the same one for a repeated
                // order. The token goes with it, so that only the worker of this machine can join.
                let worker_id = format!("wrk-{}", Uuid::new_v4());
                let order = SpawnWorkerRequest {
                    worker_id: worker_id.clone(),
                    instance_type: instance_type.clone(),
                    vram_required_mb: topo.model.vram_required_mb,
                    container_image: self.worker_image.clone(),
                    bootstrap: WorkerBootstrapPayload {
                        worker_id: Some(worker_id.clone()),
                        join_token: Uuid::new_v4().to_string(),
                        ..bootstrap.clone()
                    },
                };
                let machine = CloudMachine::new(
                    &order,
                    candidate.clone(),
                    target_key.clone(),
                    max_concurrent,
                    idle_override,
                );
                self.machines.insert(worker_id, Arc::clone(&machine));

                let err = match provider.spawn(&order).await {
                    Ok(handle) => {
                        info!(
                            model_id = %topo.model.id,
                            provider_id = %candidate.id,
                            instance_type = %instance_type,
                            instance_id = %handle.instance_id,
                            "spawned cloud GPU replica; awaiting worker registration"
                        );
                        self.machine_exists(&machine, handle.instance_id);
                        return Ok(Some(machine));
                    }
                    Err(err) => err,
                };
                self.machine_not_created(&machine).await;
                warn!(
                    model_id = %topo.model.id,
                    provider_id = %candidate.id,
                    instance_type = %instance_type,
                    error = %format!("{err:#}"),
                    "the provider has not created a machine"
                );
                failed.push(FailedAttempt::new(&candidate, Some(instance_type), &err));
                // Otherwise the next type would get the same answer, or there may be a machine already
                if err.failure != SpawnFailure::InstanceTypeRefused {
                    break;
                }
            }
        }

        Err(anyhow!(for_clients(failed)))
    }

    async fn run_idle_reaper_loop(self: Arc<Self>) {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        loop {
            ticker.tick().await;
            let now = now_epoch_ms();
            let model_keys: Vec<String> = self.slots.iter().map(|e| e.key().clone()).collect();

            for model_id in model_keys {
                let slot = self.slot_for(&model_id);
                let mut on_nodes: Vec<Arc<WarmWorker>> = Vec::new();
                {
                    let mut guard = slot.lock().await;
                    let (idle, in_use): (Vec<_>, Vec<_>) = guard
                        .workers
                        .drain(..)
                        .partition(|worker| worker.is_idle_at(now));
                    guard.workers = in_use;
                    for worker in idle {
                        info!(
                            worker_id = %worker.worker_id,
                            instance_id = %worker.provider_instance_id(),
                            model_id = %worker.model_id,
                            idle_timeout_sec = worker.idle_timeout_sec,
                            "idle TTL reached -> scaling worker down to zero"
                        );
                        match &worker.host {
                            WorkerHost::Rented(machine) => {
                                self.give_up(&mut guard, machine);
                            }
                            WorkerHost::Nodes(_) => on_nodes.push(worker),
                        }
                    }
                }

                for worker in on_nodes {
                    if let Err(err) = self.tunnels.stop_standby_worker(&worker.worker_id).await {
                        warn!(
                            worker_id = %worker.worker_id,
                            error = %err,
                            "failed stopping standby tunnel worker"
                        );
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Otherwise, a request could count its start where no other request looks for it.
    #[tokio::test]
    async fn an_empty_slot_stays_until_the_last_one_has_left_it() {
        let nowhere = "http://127.0.0.1:1".to_string();
        let coordinator =
            ScaleToZeroCoordinator::new(nowhere.clone(), String::new(), nowhere, String::new());
        let first = coordinator.slot_for("model");
        let second = coordinator.slot_for("model");
        drop(first);
        assert_eq!(coordinator.remembered_names().await, ["model"]);
        drop(second);
        assert_eq!(coordinator.remembered_names().await, [""; 0]);
    }

    #[test]
    fn a_blank_image_setting_counts_as_none() {
        let published = format!("ghcr.io/neargpu/worker-cuda:{}", env!("CARGO_PKG_VERSION"));
        for setting in [None, Some(""), Some("  ")] {
            assert_eq!(worker_image(setting), published);
        }
        let own = "registry.example.com/worker:1";
        assert_eq!(worker_image(Some(own)), own);
        assert_eq!(worker_image(Some(&format!(" {own}\n"))), own);
    }
}
