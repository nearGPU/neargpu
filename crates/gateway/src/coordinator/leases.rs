//! Picks up the machines that an earlier run of the gateway has rented.
//!
//! The gateway knows them only from their leases. It rents no machine before it has read those, because
//! that could be a second one next to one that it is about to find.

use super::{
    ScaleToZeroCoordinator, WarmWorker, idle_timeout_or,
    machines::{
        CloudMachine, FleetMachineSnapshot, LONGEST_LEASE_PAUSE, MachineState, is_http, pause_after,
    },
};
use anyhow::{Context, Result};
use futures_util::future::join_all;
use neargpu_protocol::{PersistedWorkerLease, ProviderRecord};
use neargpu_provisioner::http_client;
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::time::sleep;
use tracing::{error, info, warn};

#[derive(Deserialize)]
struct LeaseList {
    /// Not decoded yet, so that a lease that makes no sense holds up only itself
    leases: Vec<Value>,
}

impl ScaleToZeroCoordinator {
    pub(super) fn knows_earlier_machines(&self) -> bool {
        self.knows_earlier_machines.load(Ordering::SeqCst)
    }

    /// Asks for the leases until the Control Plane returns them, and as long as there is one that the
    /// gateway cannot make use of.
    pub(super) async fn find_earlier_machines(self: Arc<Self>) {
        let mut failures = 0;
        loop {
            let pause = match self.reconcile_persisted_leases().await {
                Ok(0) => return,
                Ok(_) => {
                    failures = 0;
                    self.timing.second_look
                }
                Err(err) => {
                    failures += 1;
                    let pause = pause_after(failures, self.timing.lease_pause, LONGEST_LEASE_PAUSE);
                    warn!(
                        error = %format!("{err:#}"),
                        retry_in = ?pause,
                        "the control plane has not returned the worker leases; no cloud machine starts before that"
                    );
                    pause
                }
            };
            sleep(pause).await;
        }
    }

    /// Asks for the leases now, unless the gateway has read them already.
    pub(super) async fn ensure_earlier_machines_known(self: &Arc<Self>) -> Result<()> {
        let _reading = self.reconcile_lock.lock().await;
        if !self.knows_earlier_machines() {
            self.read_leases().await?;
        }
        Ok(())
    }

    /// Reads the leases and decides about every machine that the gateway has not known before. Returns
    /// how many leases it could not make use of.
    pub async fn reconcile_persisted_leases(self: &Arc<Self>) -> Result<usize> {
        let _reading = self.reconcile_lock.lock().await;
        self.read_leases().await
    }

    async fn read_leases(self: &Arc<Self>) -> Result<usize> {
        let list: LeaseList = self
            .control_plane
            .request(Method::GET, "/internal/leases")
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .context("failed fetching persisted worker_leases from Control Plane")?
            .error_for_status()
            .context("Control Plane returned error on GET /internal/leases")?
            .json()
            .await
            .context("failed decoding the list of worker_leases")?;
        let leases = list.leases.into_iter().map(|lease| self.use_lease(lease));
        let unusable: Vec<_> = join_all(leases).await.into_iter().flatten().collect();
        let count = unusable.len();
        *self.unusable.lock().expect("unusable leases lock") = unusable;
        self.knows_earlier_machines.store(true, Ordering::SeqCst);
        Ok(count)
    }

    /// Returns the machine of a lease if the gateway can neither use nor delete it.
    async fn use_lease(self: &Arc<Self>, mut lease: Value) -> Option<FleetMachineSnapshot> {
        let field = |name: &str| lease[name].as_str().unwrap_or_default().to_string();
        let mut machine = FleetMachineSnapshot {
            worker_id: field("workerId"),
            model_id: field("modelId"),
            provider_id: field("providerId"),
            provider_kind: None,
            provider_instance_id: Some(field("providerInstanceId")),
            instance_type: None,
            state: MachineState::Deleting,
            start_error: None,
            deletion_error: None,
        };
        // This gateway has rented the machine itself, or has found it before
        if self.machines.contains_key(&machine.worker_id) {
            return None;
        }
        // Decoded by itself, because an error could quote its credentials
        let provider = lease.get_mut("provider").map(Value::take);
        let provider = serde_json::from_value::<ProviderRecord>(provider.unwrap_or_default());
        let lease = serde_json::from_value::<PersistedWorkerLease>(lease);
        let problem = match (lease, provider) {
            (Ok(lease), Ok(provider)) => {
                self.use_machine(lease, provider).await;
                return None;
            }
            (Err(err), _) => format!("its lease makes no sense: {err}"),
            (Ok(_), Err(_)) => {
                "the control plane has no readable record of its provider".to_string()
            }
        };
        error!(
            worker_id = %machine.worker_id,
            provider_id = %machine.provider_id,
            instance_id = %machine.provider_instance_id.as_deref().unwrap_or_default(),
            "cannot use or delete a rented machine that may still run: {problem}"
        );
        machine.deletion_error = Some(problem);
        Some(machine)
    }

    /// Goes on with a machine if its worker still answers or may come back, and deletes it otherwise.
    async fn use_machine(self: &Arc<Self>, lease: PersistedWorkerLease, provider: ProviderRecord) {
        let address = &lease.inference_base_url;
        let state = if is_http(address) {
            let healthy = is_healthy(address).await;
            healthy.then_some(MachineState::Ready)
        } else {
            // Without the hash of its token, nobody can tell whether a worker is the one from before
            let may_return = !address.is_empty() && lease.join_token_hash.is_some();
            may_return.then_some(MachineState::Reconnecting)
        };
        if let Some(state) = state {
            self.readopt(lease, provider, state).await;
            return;
        }
        info!(
            worker_id = %lease.worker_id,
            instance_id = %lease.provider_instance_id,
            model_id = %lease.model_id,
            "deleting a machine that an earlier run of the gateway has left behind"
        );
        let machine = CloudMachine::from_lease(lease, provider, MachineState::Deleting, None, 1);
        self.machine_found(&machine);
        let slot = self.slot_for(&machine.model_id);
        self.give_up(&mut *slot.lock().await, &machine);
    }

    async fn readopt(
        self: &Arc<Self>,
        mut lease: PersistedWorkerLease,
        provider: ProviderRecord,
        state: MachineState,
    ) {
        let by_default = self.fetch_deployment_topology(&lease.model_id, None).await;
        let targeted = self
            .fetch_deployment_topology(&lease.model_id, Some(&lease.provider_id))
            .await;

        let is_default_eligible = by_default.as_ref().map_or(true, |topology| {
            topology.provider.id == lease.provider_id
                || topology
                    .fallback_providers
                    .iter()
                    .any(|fallback| fallback.id == lease.provider_id)
        });
        let explicit_target = (!is_default_eligible).then(|| lease.provider_id.clone());

        let topology = match targeted.as_ref().or(by_default.as_ref()) {
            Ok(topology) => Some(topology),
            Err(err) => {
                warn!(
                    worker_id = %lease.worker_id,
                    model_id = %lease.model_id,
                    error = %format!("{err:#}"),
                    "cannot look up the limits of the deployment that a persisted lease belongs to"
                );
                None
            }
        };
        let max_replicas =
            topology.map(|topology| topology.deployment.max_replicas.max(1) as usize);
        let max_concurrent = topology.map_or(4, |topology| {
            topology.deployment.max_concurrent_per_worker.max(1) as usize
        });
        lease.engine = lease
            .engine
            .or_else(|| topology.map(|topology| topology.model.engine.clone()));
        lease.idle_timeout_sec = idle_timeout_or(lease.idle_timeout_sec);

        info!(
            worker_id = %lease.worker_id,
            instance_id = %lease.provider_instance_id,
            model_id = %lease.model_id,
            address = %lease.inference_base_url,
            "re-adopted the worker of a persisted lease"
        );
        let slot = self.slot_for(&lease.model_id);
        let mut guard = slot.lock().await;
        if let Ok(topology) = by_default {
            guard.default_primary_provider_id = Some(topology.provider.id);
        }
        if max_replicas.is_some() {
            let target = guard.target_state_mut(&explicit_target);
            target.max_replicas = target.max_replicas.max(max_replicas);
        }

        let address = lease.inference_base_url.clone();
        let machine =
            CloudMachine::from_lease(lease, provider, state, explicit_target, max_concurrent);
        self.machine_found(&machine);
        guard
            .workers
            .push(Arc::new(WarmWorker::on_machine(&machine, address)));
        if state == MachineState::Reconnecting {
            self.worker_lost(&machine);
        }
    }
}

/// Whether a worker with an address of its own still answers.
async fn is_healthy(address: &str) -> bool {
    let health = format!("{}/health", address.trim_end_matches('/'));
    let Ok(http) = http_client().timeout(Duration::from_secs(3)).build() else {
        return false;
    };
    let answer = http.get(health).send().await;
    answer.is_ok_and(|answer| answer.status().is_success())
}
