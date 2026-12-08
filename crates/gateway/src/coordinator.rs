use crate::tunnel::TunnelRegistry;
use anyhow::{Context, Result, anyhow};
use dashmap::DashMap;
use neargpu_protocol::{
    NodeRegistrationRequest, ProviderKind, ProviderRecord, ResolvedDeploymentTopology,
    WorkerBootstrapPayload,
};
use neargpu_provisioner::{InstanceHandle, SpawnWorkerRequest, build_provider_from_record};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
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

pub struct WarmWorker {
    pub worker_id: String,
    pub provider_instance_id: String,
    pub deployment_id: String,
    pub model_id: String,
    pub inference_base_url: String,
    pub provider_record: ProviderRecord,
    pub idle_timeout_sec: u64,
    pub in_flight: AtomicUsize,
    pub last_active_ms: AtomicU64,
}

impl WarmWorker {
    pub fn mark_active(&self) {
        self.last_active_ms.store(now_epoch_ms(), Ordering::SeqCst);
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
    provider_record: ProviderRecord,
    idle_timeout_sec: u64,
    bootstrap: WorkerBootstrapPayload,
}

#[derive(Default)]
struct ModelSlot {
    workers: Vec<Arc<WarmWorker>>,
    waking: Option<Arc<Notify>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetWorkerSnapshot {
    pub worker_id: String,
    pub provider_instance_id: String,
    pub model_id: String,
    pub inference_base_url: String,
    pub in_flight: usize,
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
    slots: DashMap<String, Arc<Mutex<ModelSlot>>>,
    pending_joins: DashMap<String, PendingJoin>,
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
            slots: DashMap::new(),
            pending_joins: DashMap::new(),
            tunnels: TunnelRegistry::new(),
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

    #[cfg(test)]
    pub fn seed_pending_join_for_test(&self, join_token: String, bootstrap: WorkerBootstrapPayload) {
        use neargpu_protocol::{ProviderKind, ProviderRecord};
        self.pending_joins.insert(
            join_token,
            PendingJoin {
                provider_record: ProviderRecord {
                    id: "test-prov".to_string(),
                    name: "Test".to_string(),
                    kind: ProviderKind::Runpod,
                    endpoint_url: None,
                    region: "us-east-1".to_string(),
                    credentials: None,
                    s3_endpoint_url: None,
                },
                idle_timeout_sec: 600,
                bootstrap,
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

    pub async fn has_warm_worker(&self, model_id: &str) -> bool {
        let slot = self.slot_for(model_id);
        let guard = slot.lock().await;
        !guard.workers.is_empty()
    }

    pub fn lookup_bootstrap(&self, join_token: &str) -> Option<WorkerBootstrapPayload> {
        self.pending_joins
            .get(join_token)
            .map(|p| p.bootstrap.clone())
    }

    pub async fn register_node(&self, req: NodeRegistrationRequest) -> Result<bool> {
        let Some((_, pending)) = self.pending_joins.remove(&req.join_token) else {
            warn!(worker_id = %req.worker_id, "rejected node registration with unknown join_token");
            return Ok(false);
        };

        let worker = Arc::new(WarmWorker {
            worker_id: req.worker_id,
            provider_instance_id: req.provider_instance_id,
            deployment_id: req.deployment_id,
            model_id: req.model_id.clone(),
            inference_base_url: req.inference_base_url,
            provider_record: pending.provider_record,
            idle_timeout_sec: pending.idle_timeout_sec,
            in_flight: AtomicUsize::new(0),
            last_active_ms: AtomicU64::new(now_epoch_ms()),
        });

        let slot = self.slot_for(&req.model_id);
        let mut guard = slot.lock().await;
        guard.workers.push(worker);
        if let Some(notify) = guard.waking.take() {
            notify.notify_waiters();
        }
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
                    provider_instance_id: w.provider_instance_id.clone(),
                    model_id: w.model_id.clone(),
                    inference_base_url: w.inference_base_url.clone(),
                    in_flight: w.in_flight.load(Ordering::SeqCst),
                    idle_ms: now.saturating_sub(last),
                    idle_timeout_sec: w.idle_timeout_sec,
                });
            }
        }
        out
    }

    /// Acquires a warm worker using sticky prefix hashing, or triggers a single-flight scale-up from 0
    /// and waits until the new GPU worker registers READY.
    pub async fn acquire_worker(
        self: &Arc<Self>,
        model_id: &str,
        prefix_hash: u64,
    ) -> Result<ActiveWorkerLease> {
        let started = Instant::now();
        let timeout = Duration::from_secs(180);

        loop {
            let notify_to_wait = {
                let slot = self.slot_for(model_id);
                let mut guard = slot.lock().await;

                if !guard.workers.is_empty() {
                    let idx = (prefix_hash as usize) % guard.workers.len();
                    let chosen = Arc::clone(&guard.workers[idx]);
                    chosen.in_flight.fetch_add(1, Ordering::SeqCst);
                    chosen.mark_active();
                    return Ok(ActiveWorkerLease {
                        worker: chosen,
                        cold_start_ms: started.elapsed().as_millis() as u64,
                    });
                }

                if let Some(ref existing_notify) = guard.waking {
                    Arc::clone(existing_notify)
                } else {
                    let new_notify = Arc::new(Notify::new());
                    guard.waking = Some(Arc::clone(&new_notify));
                    let this = Arc::clone(self);
                    let model_owned = model_id.to_string();
                    let wake_notify = Arc::clone(&new_notify);
                    tokio::spawn(async move {
                        if let Err(err) = this.trigger_cold_start(&model_owned).await {
                            warn!(model_id = %model_owned, error = %err, "cold-start provisioning failed");
                            let slot = this.slot_for(&model_owned);
                            let mut g = slot.lock().await;
                            g.waking = None;
                            wake_notify.notify_waiters();
                        }
                    });
                    new_notify
                }
            };

            let remaining = timeout.checked_sub(started.elapsed()).ok_or_else(|| {
                anyhow!("timed out waiting for cold-start GPU worker for model '{model_id}'")
            })?;

            tokio::time::timeout(remaining, notify_to_wait.notified())
                .await
                .map_err(|_| anyhow!("cold-start wait exceeded timeout for '{model_id}'"))?;

            // Check if cold start failed and cleared `waking` without adding workers
            {
                let slot = self.slot_for(model_id);
                let guard = slot.lock().await;
                if guard.workers.is_empty() && guard.waking.is_none() {
                    return Err(anyhow!(
                        "failed provisioning GPU worker for model '{model_id}'"
                    ));
                }
            }
        }
    }

    async fn trigger_cold_start(&self, model_id: &str) -> Result<()> {
        info!(model_id = %model_id, "scale=0 -> fetching deployment spec & provisioning GPU worker");
        let topo: ResolvedDeploymentTopology = self
            .http
            .get(format!(
                "{}/internal/deployments/{}",
                self.control_plane_url, model_id
            ))
            .header("x-internal-secret", &self.internal_secret)
            .send()
            .await
            .context("failed querying Control Plane for deployment topology")?
            .error_for_status()
            .with_context(|| format!("unknown or unconfigured model '{model_id}'"))?
            .json()
            .await?;

        let join_token = Uuid::new_v4().to_string();
        let provider_creds = topo.provider.credentials.as_ref();
        let s3_endpoint = std::env::var("S3_ENDPOINT_URL")
            .ok()
            .or_else(|| topo.provider.s3_endpoint_url.clone())
            .or_else(|| provider_creds.and_then(|c| c.s3_endpoint_url.clone()))
            .or_else(|| topo.provider.endpoint_url.clone());
        let s3_region = provider_creds
            .and_then(|c| c.s3_region.clone())
            .unwrap_or_else(|| topo.provider.region.clone());

        let bootstrap = WorkerBootstrapPayload {
            deployment_id: topo.deployment.id.clone(),
            model_id: topo.model.id.clone(),
            s3_uri: topo.model.s3_uri.clone(),
            s3_endpoint_url: s3_endpoint,
            s3_region,
            s3_access_key_id: provider_creds.and_then(|c| c.s3_access_key_id.clone()),
            s3_secret_access_key: provider_creds.and_then(|c| c.s3_secret_access_key.clone()),
            engine: topo.model.engine.clone(),
            engine_config: topo.model.engine_config.clone(),
            gateway_control_url: self.gateway_control_url.clone(),
            join_token: join_token.clone(),
            cluster_token: self.cluster_token.clone(),
        };

        let idle_override = std::env::var("IDLE_TIMEOUT_OVERRIDE_SEC")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(topo.deployment.idle_timeout_sec);

        self.pending_joins.insert(
            join_token.clone(),
            PendingJoin {
                provider_record: topo.provider.clone(),
                idle_timeout_sec: idle_override,
                bootstrap: bootstrap.clone(),
            },
        );

        if topo.provider.kind == ProviderKind::RemoteNode {
            self.pending_joins.remove(&join_token);
            let Some((node_id, worker_id)) = self
                .tunnels
                .claim_and_spawn_standby(topo.model.vram_required_mb, bootstrap)
                .await?
            else {
                return Err(anyhow!(
                    "no connected idle standby remote-node with >= {} MiB VRAM",
                    topo.model.vram_required_mb
                ));
            };

            let worker = Arc::new(WarmWorker {
                worker_id: worker_id.clone(),
                provider_instance_id: node_id,
                deployment_id: topo.deployment.id,
                model_id: topo.model.id.clone(),
                inference_base_url: format!("tunnel://{worker_id}"),
                provider_record: topo.provider,
                idle_timeout_sec: idle_override,
                in_flight: AtomicUsize::new(0),
                last_active_ms: AtomicU64::new(now_epoch_ms()),
            });
            let slot = self.slot_for(&topo.model.id);
            let mut guard = slot.lock().await;
            guard.workers.push(worker);
            if let Some(notify) = guard.waking.take() {
                notify.notify_waiters();
            }
            return Ok(());
        }

        let provider = build_provider_from_record(&topo.provider).await?;
        if let Err(err) = provider
            .spawn(&SpawnWorkerRequest {
                instance_type: topo.deployment.instance_type,
                vram_required_mb: topo.model.vram_required_mb,
                container_image: self.worker_image.clone(),
                bootstrap,
            })
            .await
        {
            self.pending_joins.remove(&join_token);
            return Err(err);
        }

        Ok(())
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
                    info!(
                        worker_id = %expired.worker_id,
                        instance_id = %expired.provider_instance_id,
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
                                instance_id: expired.provider_instance_id.clone(),
                            };
                            if let Err(err) = provider.terminate(&handle).await {
                                warn!(
                                    instance_id = %expired.provider_instance_id,
                                    error = %err,
                                    "provider termination call failed during scale-to-zero"
                                );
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

/// Computes a fast deterministic 64-bit hash of the conversation prefix (`system` + `tools` + first message)
/// so multi-turn coding harnesses stick to the replica holding their warm KV cache.
pub fn compute_prefix_hash(payload: &serde_json::Value) -> u64 {
    let mut hasher = Sha256::new();
    if let Some(tools) = payload.get("tools") {
        if let Ok(bytes) = serde_json::to_vec(tools) {
            hasher.update(&bytes);
        }
    }
    if let Some(system) = payload.get("system") {
        if let Ok(bytes) = serde_json::to_vec(system) {
            hasher.update(&bytes);
        }
    }
    if let Some(msgs) = payload.get("messages").and_then(|m| m.as_array()) {
        for msg in msgs.iter().take(2) {
            if let Ok(bytes) = serde_json::to_vec(msg) {
                hasher.update(&bytes);
            }
        }
    }
    let digest = hasher.finalize();
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(arr)
}
