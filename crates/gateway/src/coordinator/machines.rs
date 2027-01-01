//! The machines that the gateway rents from cloud providers, and their leases at the Control Plane.
//!
//! A lease is all that a restarted gateway knows of a machine. So there is one from the moment the
//! provider has returned the machine's ID until it has deleted the machine.

use super::{
    FailedAttempt, ModelSlot, ScaleToZeroCoordinator, WarmWorker, env_timeout_ms, for_clients,
    sentences,
};
use crate::tunnel::{NOT_YET, REFUSED, TunnelSession};
use anyhow::{Context, Result, ensure};
use axum::extract::ws::CloseCode;
use neargpu_protocol::{
    EngineKind, NodeRegistrationRequest, NodeStartFailedRequest, PersistedWorkerLease,
    ProviderKind, ProviderRecord, WorkerBootstrapPayload,
};
use neargpu_provisioner::{
    ComputeProvider, InstanceHandle, InstanceState, InstanceStatus, SpawnWorkerRequest,
    Termination, build_provider_from_record, clean_message, successful,
};
use reqwest::Method;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{fmt, sync::Arc, time::Duration};
use tokio::{
    select,
    sync::watch,
    time::{Instant, sleep, sleep_until, timeout},
};
use tracing::{info, warn};

/// The longest pause before the Control Plane gets a lease again that it did not take.
pub(super) const LONGEST_LEASE_PAUSE: Duration = Duration::from_secs(60);

/// The longest pause before a provider is asked again about a machine that is starting.
const LONGEST_QUESTION_PAUSE: Duration = Duration::from_secs(60);

/// The longest pause before a provider is asked again to delete a machine.
const LONGEST_DELETION_PAUSE: Duration = Duration::from_secs(5 * 60);

/// How long the gateway waits for others. Tests wait less.
#[derive(Clone, Copy)]
pub struct MachineTiming {
    /// For the worker of a new machine to join
    pub join: Duration,
    /// Before a provider is asked for the first time how a new machine is doing
    pub first_question: Duration,
    /// Before it is asked again. Doubles with each failure.
    pub question_pause: Duration,
    /// For a worker that has lost its connection to come back. Zero if its machine is to go at once.
    pub reconnect: Duration,
    /// For a sign of life from a connected worker, before its connection counts as broken
    pub silence: Duration,
    /// Before the Control Plane gets a lease again that it did not take. Doubles with each failure.
    pub lease_pause: Duration,
    /// Before a provider is asked again to delete a machine. Doubles with each failure.
    pub deletion_pause: Duration,
    /// For a provider to know every machine that it has created. EC2 can take a few minutes.
    pub settling: Duration,
    /// Before the gateway looks again at the leases that it could not make use of
    pub second_look: Duration,
}

impl MachineTiming {
    pub fn from_env() -> Self {
        Self {
            join: Duration::from_millis(env_timeout_ms("WORKER_JOIN_TIMEOUT_SEC", 180)),
            first_question: Duration::from_secs(2),
            question_pause: Duration::from_secs(10),
            reconnect: reconnect_window(std::env::var("WORKER_RECONNECT_TIMEOUT_SEC").ok()),
            silence: Duration::from_secs(60),
            lease_pause: Duration::from_secs(1),
            deletion_pause: Duration::from_secs(5),
            settling: Duration::from_secs(5 * 60),
            second_look: Duration::from_secs(60),
        }
    }
}

/// A minute, unless the setting is a number of seconds. Unlike for other settings, `0` means zero.
fn reconnect_window(setting: Option<String>) -> Duration {
    let seconds = setting.and_then(|setting| setting.trim().parse().ok());
    Duration::from_secs(seconds.unwrap_or(60))
}

/// The pause after this many failures in a row: `first`, and then twice as long each time.
pub(super) fn pause_after(failures: u32, first: Duration, longest: Duration) -> Duration {
    let doubled = 2u32.saturating_pow(failures.saturating_sub(1));
    first.saturating_mul(doubled).min(longest)
}

fn hash_of(join_token: &str) -> String {
    format!("{:x}", Sha256::digest(join_token))
}

pub(super) fn is_http(address: &str) -> bool {
    address.starts_with("http://") || address.starts_with("https://")
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MachineState {
    /// The worker has not joined yet.
    Starting,
    Ready,
    /// The worker has lost its connection and may come back.
    Reconnecting,
    /// Nobody needs the machine any more.
    Deleting,
    /// The provider has deleted the machine, or has never created it.
    Gone,
}

#[derive(Clone)]
struct Instance {
    /// What the provider calls the machine
    id: String,
    /// When the provider has returned the ID, or this gateway has found it in a lease
    known_since: Instant,
}

impl Instance {
    fn known_from_now_on(id: String) -> Self {
        Self {
            id,
            known_since: Instant::now(),
        }
    }
}

#[derive(Clone)]
struct Progress {
    state: MachineState,
    /// Unknown until the provider has answered the create call
    instance: Option<Instance>,
    /// Where the worker answers requests. Empty until it has joined, and once nobody needs it any more.
    /// So a restarted gateway can tell from the lease whether to wait for a worker.
    address: String,
    /// Why the worker has last failed to start
    reported: Option<String>,
    /// What the provider has last said about the machine during its start
    provider_says: Option<String>,
    /// When the worker has last lost its connection
    last_lost: Option<Instant>,
    /// Why the last attempt to delete the machine has failed
    deletion_error: Option<String>,
}

impl Progress {
    /// What the worker and the provider have said about the start of the machine.
    fn start_hints(&self) -> Vec<String> {
        let reported = self.reported.as_ref();
        let says = self.provider_says.as_ref();
        reported
            .map(|reason| format!("The worker has reported: {reason}"))
            .into_iter()
            .chain(says.map(|message| format!("The provider says: {message}")))
            .collect()
    }
}

/// What a provider has answered so far about a machine that is starting.
#[derive(Default)]
struct Answers {
    /// Whether it has ever known the machine
    known: bool,
    /// How many answers in a row say that the machine is not there any more
    ended: u32,
}

impl Answers {
    /// Adds an answer, and returns whether the machine counts as ended. That takes two answers in a row,
    /// because a provider can answer from data that lags behind. `settled` means that the machine is so
    /// old that its provider has to know it.
    fn add(&mut self, state: InstanceState, settled: bool) -> bool {
        match state {
            InstanceState::Pending | InstanceState::Running => {
                self.known = true;
                self.ended = 0;
            }
            InstanceState::Terminated => {
                self.known = true;
                self.ended += 1;
            }
            InstanceState::NotFound if self.known || settled => self.ended += 1,
            // Perhaps the provider has only not found the machine yet
            InstanceState::NotFound | InstanceState::Unknown => {}
        }
        self.ended >= 2
    }
}

/// Why a machine was given up before its worker had joined.
///
/// `{}` is for clients. `{:#}` is for the operator: it adds what the worker and the provider have said.
struct NoWorker {
    reason: String,
    details: String,
}

impl fmt::Display for NoWorker {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(if f.alternate() {
            &self.details
        } else {
            &self.reason
        })
    }
}

/// A rented machine, as the fleet shows it.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetMachineSnapshot {
    pub worker_id: String,
    pub model_id: String,
    pub provider_id: String,
    /// Missing if the Control Plane has no readable record of the provider
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_kind: Option<ProviderKind>,
    /// Missing until the provider has answered the create call
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<String>,
    /// Missing if an earlier run of the gateway has ordered the machine
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_type: Option<String>,
    pub state: MachineState,
    /// What the worker and the provider have said while the machine is starting, if anything
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletion_error: Option<String>,
}

/// A rented machine, from the call that creates it until the provider has deleted it.
///
/// Whether its worker is in rotation only changes while the slot of its model is locked, so that the
/// slot and the machine's state always say the same.
pub(super) struct CloudMachine {
    /// Chosen by the gateway, like everything else here that a worker could also claim about itself
    pub(super) worker_id: String,
    pub(super) deployment_id: Option<String>,
    pub(super) model_id: String,
    pub(super) engine: Option<EngineKind>,
    /// What this gateway has ordered. The lease doesn't say it.
    instance_type: Option<String>,
    pub(super) provider: ProviderRecord,
    /// The provider that a request has to ask for, as in `model@provider`, to get this machine
    pub(super) explicit_target: Option<String>,
    pub(super) max_concurrent: usize,
    pub(super) idle_timeout_sec: u64,
    /// SHA-256 of the token with which the machine's worker identifies itself
    join_token_hash: Option<String>,
    /// What the worker was started with, if this gateway has started it
    bootstrap: Option<WorkerBootstrapPayload>,
    progress: watch::Sender<Progress>,
}

impl CloudMachine {
    /// A machine that the provider is about to create.
    pub(super) fn new(
        order: &SpawnWorkerRequest,
        provider: ProviderRecord,
        explicit_target: Option<String>,
        max_concurrent: usize,
        idle_timeout_sec: u64,
    ) -> Arc<Self> {
        let bootstrap = order.bootstrap.clone();
        Arc::new(Self {
            worker_id: order.worker_id.clone(),
            deployment_id: Some(bootstrap.deployment_id.clone()),
            model_id: bootstrap.model_id.clone(),
            engine: Some(bootstrap.engine.clone()),
            instance_type: Some(order.instance_type.clone()),
            provider,
            explicit_target,
            max_concurrent,
            idle_timeout_sec,
            join_token_hash: Some(hash_of(&bootstrap.join_token)),
            bootstrap: Some(bootstrap),
            progress: watch::Sender::new(Progress {
                state: MachineState::Starting,
                instance: None,
                address: String::new(),
                reported: None,
                provider_says: None,
                last_lost: None,
                deletion_error: None,
            }),
        })
    }

    /// A machine from an earlier run of the gateway.
    pub(super) fn from_lease(
        lease: PersistedWorkerLease,
        provider: ProviderRecord,
        state: MachineState,
        explicit_target: Option<String>,
        max_concurrent: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            worker_id: lease.worker_id,
            deployment_id: lease.deployment_id,
            model_id: lease.model_id,
            engine: lease.engine,
            instance_type: None,
            provider,
            explicit_target,
            max_concurrent,
            idle_timeout_sec: lease.idle_timeout_sec,
            join_token_hash: lease.join_token_hash,
            bootstrap: None,
            progress: watch::Sender::new(Progress {
                state,
                instance: Some(Instance::known_from_now_on(lease.provider_instance_id)),
                address: lease.inference_base_url,
                reported: None,
                provider_says: None,
                last_lost: None,
                deletion_error: None,
            }),
        })
    }

    pub(super) fn state(&self) -> MachineState {
        self.progress.borrow().state
    }

    pub(super) fn set_state(&self, state: MachineState) {
        self.progress.send_modify(|progress| progress.state = state);
    }

    fn address(&self) -> String {
        self.progress.borrow().address.clone()
    }

    pub(super) fn instance_id(&self) -> Option<String> {
        let progress = self.progress.borrow();
        progress
            .instance
            .as_ref()
            .map(|instance| instance.id.clone())
    }

    /// Makes one short line of a text from outside about this machine, without any secret of its order.
    fn clean(&self, text: &str) -> Option<String> {
        clean_message(text, self.bootstrap.as_ref()?, &self.provider)
    }

    /// The client of the provider, and what the provider calls the machine.
    async fn at_provider(
        &self,
        instance: &Instance,
    ) -> Result<(Box<dyn ComputeProvider>, InstanceHandle)> {
        let provider = build_provider_from_record(&self.provider)
            .await
            .context("failed building the provider's client")?;
        let handle = InstanceHandle {
            provider_kind: self.provider.kind.clone(),
            instance_id: instance.id.clone(),
        };
        Ok((provider, handle))
    }

    /// Asks the provider how the machine is doing.
    async fn ask_provider(&self, instance: &Instance) -> Result<InstanceStatus> {
        let (provider, handle) = self.at_provider(instance).await?;
        provider.status(&handle).await
    }

    /// Why no worker has joined from this machine. `reason` is what clients get to know.
    fn without_worker(&self, reason: String) -> NoWorker {
        let progress = self.progress.borrow();
        let mut details = vec![reason.clone()];
        // A wrong address is a likely mistake, and the silence of the worker is the only sign of it
        if let (None, Some(order)) = (&progress.reported, &self.bootstrap) {
            let address = &order.gateway_control_url;
            details.push(format!("The worker has reported nothing to {address}"));
        }
        details.extend(progress.start_hints());
        NoWorker {
            reason,
            details: sentences(&details),
        }
    }

    fn snapshot(&self) -> FleetMachineSnapshot {
        let progress = self.progress.borrow().clone();
        let starting = progress.state == MachineState::Starting;
        let hints = progress.start_hints();
        FleetMachineSnapshot {
            worker_id: self.worker_id.clone(),
            model_id: self.model_id.clone(),
            provider_id: self.provider.id.clone(),
            provider_kind: Some(self.provider.kind.clone()),
            provider_instance_id: progress.instance.map(|instance| instance.id),
            instance_type: self.instance_type.clone(),
            state: progress.state,
            start_error: (starting && !hints.is_empty()).then(|| sentences(&hints)),
            deletion_error: progress.deletion_error,
        }
    }

    /// What the Control Plane should know about the machine: nothing before the provider has returned
    /// its ID, and nothing once it is gone.
    fn lease(&self, progress: &Progress) -> Option<serde_json::Value> {
        if progress.state == MachineState::Gone {
            return None;
        }
        let lease = PersistedWorkerLease {
            worker_id: self.worker_id.clone(),
            deployment_id: self.deployment_id.clone(),
            model_id: self.model_id.clone(),
            provider_id: self.provider.id.clone(),
            provider_instance_id: progress.instance.as_ref()?.id.clone(),
            inference_base_url: progress.address.clone(),
            join_token_hash: self.join_token_hash.clone(),
            engine: self.engine.clone(),
            idle_timeout_sec: self.idle_timeout_sec.max(1),
            provider: None,
        };
        Some(serde_json::to_value(lease).expect("a lease has only fields that JSON knows"))
    }
}

impl ScaleToZeroCoordinator {
    /// Every rented machine that may still cost money.
    pub fn cloud_machine_snapshot(&self) -> Vec<FleetMachineSnapshot> {
        let known = self.machines.iter().map(|machine| machine.snapshot());
        let mut machines: Vec<_> = known
            .filter(|machine| machine.state != MachineState::Gone)
            .collect();
        machines.extend(self.unusable.lock().expect("unusable leases lock").clone());
        machines.sort_by(|a, b| {
            (&a.provider_id, &a.provider_instance_id)
                .cmp(&(&b.provider_id, &b.provider_instance_id))
        });
        machines
    }

    pub(super) fn machine_with_token(&self, join_token: &str) -> Option<Arc<CloudMachine>> {
        let hash = hash_of(join_token);
        self.machines
            .iter()
            .find(|machine| machine.join_token_hash.as_ref() == Some(&hash))
            .map(|machine| Arc::clone(machine.value()))
    }

    /// What the worker of a machine starts with, until it has joined.
    pub fn lookup_bootstrap(&self, join_token: &str) -> Option<WorkerBootstrapPayload> {
        let machine = self.machine_with_token(join_token)?;
        let starting = machine.state() == MachineState::Starting;
        machine.bootstrap.clone().filter(|_| starting)
    }

    /// Keeps why the worker of a new machine has failed to start. Returns whether the gateway waits for
    /// this worker. It goes on waiting, because the provider may start the worker again.
    pub fn start_failed(&self, report: &NodeStartFailedRequest) -> bool {
        let Some(machine) = self.machine_with_token(&report.join_token) else {
            return false;
        };
        let reason = machine.clean(&report.reason);
        let waiting = machine.progress.send_if_modified(|progress| {
            let waiting = progress.state == MachineState::Starting;
            if waiting && reason.is_some() {
                progress.reported.clone_from(&reason);
            }
            waiting
        });
        if waiting {
            warn!(
                model_id = %machine.model_id,
                provider_id = %machine.provider.id,
                instance_type = %machine.instance_type.as_deref().unwrap_or_default(),
                instance_id = %machine.instance_id().unwrap_or_default(),
                worker_id = %machine.worker_id,
                error = %reason.unwrap_or_default(),
                "the worker of a new machine has failed to start"
            );
        }
        waiting
    }

    /// Takes in a worker that listens on an address of its own.
    pub async fn register_node(&self, req: NodeRegistrationRequest) -> Result<bool> {
        // A `tunnel://` address would send this worker's requests to another one
        if !is_http(&req.inference_base_url) {
            warn!(worker_id = %req.worker_id, "rejected node registration without an HTTP address");
            return Ok(false);
        }
        Ok(self.take_in(&req, None).await.is_some())
    }

    /// Takes in a worker that is only reachable through its own connection to the gateway, for the first
    /// time or once more. Returns the ID under which it is known here, or the code with which its
    /// connection has to end.
    pub async fn register_tunnel(
        &self,
        req: &NodeRegistrationRequest,
        session: &Arc<TunnelSession>,
    ) -> Result<String, CloseCode> {
        // Before the token is looked up, because the leases can arrive at any moment
        let refusal = if self.knows_earlier_machines() {
            REFUSED
        } else {
            NOT_YET
        };
        self.take_in(req, Some(session)).await.ok_or(refusal)
    }

    /// Lets a worker answer requests if it has the join token of a machine that waits for it. The rest
    /// of its message counts for nothing, because the gateway knows better what the machine is for.
    async fn take_in(
        &self,
        req: &NodeRegistrationRequest,
        session: Option<&Arc<TunnelSession>>,
    ) -> Option<String> {
        let Some(machine) = self.machine_with_token(&req.join_token) else {
            warn!(worker_id = %req.worker_id, "rejected node registration with unknown join_token");
            return None;
        };
        let address = match session {
            Some(_) => format!("tunnel://{}", machine.worker_id),
            None => req.inference_base_url.clone(),
        };
        let slot = self.slot_for(&machine.model_id);
        let mut guard = slot.lock().await;
        let returns = match machine.state() {
            MachineState::Starting => false,
            // Perhaps before the gateway has noticed that the old connection is broken
            MachineState::Ready | MachineState::Reconnecting
                if session.is_some() && machine.address() == address =>
            {
                true
            }
            _ => {
                warn!(worker_id = %machine.worker_id, "rejected node registration with used join_token");
                return None;
            }
        };
        if let Some(session) = session {
            self.tunnels.open_worker_tunnel(&machine.worker_id, session);
        }
        machine.progress.send_modify(|progress| {
            progress.state = MachineState::Ready;
            progress.address = address.clone();
        });
        if returns {
            info!(worker_id = %machine.worker_id, "a cloud worker is back");
            guard.notify.notify_waiters();
        } else {
            guard
                .workers
                .push(Arc::new(WarmWorker::on_machine(&machine, address)));
            guard.end_provisioning(&machine.explicit_target, None);
        }
        Some(machine.worker_id.clone())
    }

    /// Records a machine from the moment its provider has returned its ID.
    pub(super) fn machine_exists(self: &Arc<Self>, machine: &Arc<CloudMachine>, id: String) {
        machine
            .progress
            .send_modify(|progress| progress.instance = Some(Instance::known_from_now_on(id)));
        tokio::spawn(Arc::clone(self).keep_lease(Arc::clone(machine), None));
    }

    /// Goes on with a machine from an earlier run of the gateway.
    pub(super) fn machine_found(self: &Arc<Self>, machine: &Arc<CloudMachine>) {
        self.machines
            .insert(machine.worker_id.clone(), Arc::clone(machine));
        let stored = machine.lease(&machine.progress.borrow());
        tokio::spawn(Arc::clone(self).keep_lease(Arc::clone(machine), stored));
    }

    /// Forgets a machine whose create call has failed. If a worker has joined all the same, nobody can
    /// ever ask the provider to delete its machine. So the worker has to end by itself.
    pub(super) async fn machine_not_created(&self, machine: &CloudMachine) {
        let slot = self.slot_for(&machine.model_id);
        let mut guard = slot.lock().await;
        if machine.state() != MachineState::Starting {
            warn!(
                worker_id = %machine.worker_id,
                provider_id = %machine.provider.id,
                "a worker has joined from a machine whose ID the provider has not returned"
            );
            self.take_out(&mut guard, machine);
            // It took the place of the replica that is still being started
            guard.begin_provisioning(&machine.explicit_target);
        }
        self.machine_gone(machine);
    }

    fn machine_gone(&self, machine: &CloudMachine) {
        machine.set_state(MachineState::Gone);
        self.machines.remove(&machine.worker_id);
    }

    /// Writes the lease of a machine whenever something in it has changed, and deletes it once the
    /// machine is gone. Repeats every call that fails. `stored` is what the Control Plane has already.
    async fn keep_lease(
        self: Arc<Self>,
        machine: Arc<CloudMachine>,
        stored: Option<serde_json::Value>,
    ) {
        // `None` after a failed call, because nobody knows then what the Control Plane has
        let mut stored = Some(stored);
        let mut failures = 0;
        let mut changes = machine.progress.subscribe();
        loop {
            let progress = changes.borrow_and_update().clone();
            let lease = machine.lease(&progress);
            if stored.as_ref() == Some(&lease) {
                if progress.state == MachineState::Gone {
                    return;
                }
                let _ = changes.changed().await;
                continue;
            }
            match self.store_lease(&machine.worker_id, lease.as_ref()).await {
                Ok(()) => {
                    stored = Some(lease);
                    failures = 0;
                }
                Err(err) => {
                    stored = None;
                    failures += 1;
                    let pause = pause_after(failures, self.timing.lease_pause, LONGEST_LEASE_PAUSE);
                    warn!(
                        worker_id = %machine.worker_id,
                        instance_id = %machine.instance_id().unwrap_or_default(),
                        error = %format!("{err:#}"),
                        retry_in = ?pause,
                        "the control plane has not taken the change of a worker lease"
                    );
                    let _ = timeout(pause, changes.changed()).await;
                }
            }
        }
    }

    /// Writes a lease, or deletes it if there is none any more.
    pub(super) async fn store_lease(
        &self,
        worker_id: &str,
        lease: Option<&serde_json::Value>,
    ) -> Result<()> {
        let leases = "/internal/leases";
        let request = match lease {
            Some(lease) => self.control_plane.request(Method::POST, leases).json(lease),
            None => {
                let path = format!("{leases}/{worker_id}");
                self.control_plane.request(Method::DELETE, &path)
            }
        };
        successful(request.timeout(Duration::from_secs(5)).send().await?)?;
        Ok(())
    }

    /// Waits for the worker of a new machine. Gives the machine up if it ends before the worker has
    /// joined, or if that takes too long. `failed` is what has not worked before at the same start.
    pub(super) async fn expect_worker(
        self: Arc<Self>,
        machine: Arc<CloudMachine>,
        mut failed: Vec<FailedAttempt>,
    ) {
        let mut changes = machine.progress.subscribe();
        let joined = changes.wait_for(|progress| progress.state != MachineState::Starting);
        let reason = select! {
            _ = joined => return,
            () = self.until_it_ends(&machine) => {
                "the machine has ended before its worker had joined".to_string()
            }
            () = sleep(self.timing.join) => {
                let seconds = self.timing.join.as_secs();
                format!("the worker has not joined within {seconds} seconds")
            }
        };
        let slot = self.slot_for(&machine.model_id);
        let mut guard = slot.lock().await;
        // The worker may have joined in the meantime
        if machine.state() != MachineState::Starting {
            return;
        }
        let err = machine.without_worker(reason);
        warn!(
            model_id = %machine.model_id,
            provider_id = %machine.provider.id,
            instance_type = %machine.instance_type.as_deref().unwrap_or_default(),
            instance_id = %machine.instance_id().unwrap_or_default(),
            worker_id = %machine.worker_id,
            error = %format!("{err:#}"),
            "no worker has joined from a rented machine; deleting it"
        );
        let attempt = FailedAttempt::new(&machine.provider, machine.instance_type.as_deref(), err);
        guard.failed_attempts.push(attempt.clone());
        failed.push(attempt);
        guard.end_provisioning(&machine.explicit_target, Some(for_clients(&failed)));
        self.give_up(&mut guard, &machine);
    }

    /// Asks the provider how a new machine is doing, until it has ended.
    async fn until_it_ends(&self, machine: &CloudMachine) {
        let mut answers = Answers::default();
        let mut failures = 0;
        let mut asked = Instant::now();
        // The first question comes early. If a worker fails at once, RunPod deletes the pod within
        // seconds, and "not found" counts only for a machine that the provider has known.
        let mut pause = self.timing.first_question;
        loop {
            sleep_until(asked + pause).await;
            asked = Instant::now();
            pause = self.timing.question_pause;
            let Some(instance) = machine.progress.borrow().instance.clone() else {
                continue;
            };
            match machine.ask_provider(&instance).await {
                Ok(status) => {
                    failures = 0;
                    if let Some(message) = status.message.and_then(|text| machine.clean(&text)) {
                        machine
                            .progress
                            .send_modify(|progress| progress.provider_says = Some(message));
                    }
                    let settled = instance.known_since.elapsed() >= self.timing.settling;
                    if answers.add(status.state, settled) {
                        return;
                    }
                }
                Err(err) => {
                    failures += 1;
                    pause = pause_after(failures, pause, LONGEST_QUESTION_PAUSE);
                    warn!(
                        worker_id = %machine.worker_id,
                        instance_id = %instance.id,
                        provider_id = %machine.provider.id,
                        error = %machine.clean(&format!("{err:#}")).unwrap_or_default(),
                        "the provider has not said how a new machine is doing"
                    );
                }
            }
        }
    }

    /// Goes on without a connection of a worker. If the worker may come back, its machine stays for a
    /// while.
    pub async fn tunnel_ended(
        self: &Arc<Self>,
        worker_id: &str,
        session: &Arc<TunnelSession>,
        may_return: bool,
    ) {
        let Some(machine) = self.machines.get(worker_id).map(|m| Arc::clone(m.value())) else {
            return;
        };
        let slot = self.slot_for(&machine.model_id);
        let mut guard = slot.lock().await;
        // Otherwise the worker has a new connection already, or nobody needs it any more
        if !self.tunnels.close_worker_tunnel(worker_id, session) {
            return;
        }
        if may_return {
            self.worker_lost(&machine);
        } else {
            self.give_up(&mut guard, &machine);
        }
    }

    /// Waits for a worker that has no connection. The slot of its model has to be locked.
    pub(super) fn worker_lost(self: &Arc<Self>, machine: &Arc<CloudMachine>) {
        let lost = Instant::now();
        machine.progress.send_modify(|progress| {
            progress.state = MachineState::Reconnecting;
            progress.last_lost = Some(lost);
        });
        tokio::spawn(Arc::clone(self).expect_return(Arc::clone(machine), lost));
    }

    /// Gives a machine up if its worker has not come back in time.
    async fn expect_return(self: Arc<Self>, machine: Arc<CloudMachine>, lost: Instant) {
        sleep(self.timing.reconnect).await;
        let slot = self.slot_for(&machine.model_id);
        let mut guard = slot.lock().await;
        // It may have come back in the meantime and be lost once more. Then it has more time.
        let still_lost = machine.state() == MachineState::Reconnecting
            && machine.progress.borrow().last_lost == Some(lost);
        if !still_lost {
            return;
        }
        warn!(
            model_id = %machine.model_id,
            worker_id = %machine.worker_id,
            instance_id = %machine.instance_id().unwrap_or_default(),
            "a cloud worker has not come back in time; deleting its machine"
        );
        self.give_up(&mut guard, &machine);
    }

    /// Deletes a machine that nobody needs any more. Every machine goes this way, whatever the reason.
    pub(super) fn give_up(self: &Arc<Self>, slot: &mut ModelSlot, machine: &Arc<CloudMachine>) {
        self.take_out(slot, machine);
        machine.progress.send_modify(|progress| {
            progress.state = MachineState::Deleting;
            progress.address.clear();
        });
        // Requests that have waited for the worker start a new machine
        slot.notify.notify_waiters();
        tokio::spawn(Arc::clone(self).delete_machine(Arc::clone(machine)));
    }

    /// Sends no more requests to the worker of a machine and tells it to end. On some providers, its
    /// machine ends with it.
    fn take_out(&self, slot: &mut ModelSlot, machine: &CloudMachine) {
        slot.workers.retain(|w| w.worker_id != machine.worker_id);
        self.tunnels.refuse_worker(&machine.worker_id);
    }

    /// Asks the provider to delete a machine until it confirms that. In a task of its own, so that a
    /// slow provider holds up nothing else.
    async fn delete_machine(self: Arc<Self>, machine: Arc<CloudMachine>) {
        // A worker can have come and gone before the provider has returned the ID of its machine
        let mut changes = machine.progress.subscribe();
        let answered = |progress: &Progress| {
            progress.instance.is_some() || progress.state == MachineState::Gone
        };
        let instance = match changes.wait_for(answered).await {
            Ok(progress) => progress.instance.clone(),
            Err(_) => None,
        };
        // Without an ID, the create call has failed
        let Some(instance) = instance else { return };

        let mut failures = 0;
        while let Err(err) = self.ask_provider_to_delete(&machine, &instance).await {
            failures += 1;
            let pause = pause_after(failures, self.timing.deletion_pause, LONGEST_DELETION_PAUSE);
            let error = format!("{err:#}");
            warn!(
                worker_id = %machine.worker_id,
                instance_id = %instance.id,
                provider_id = %machine.provider.id,
                error = %error,
                retry_in = ?pause,
                "the provider has not deleted a rented machine"
            );
            machine
                .progress
                .send_modify(|progress| progress.deletion_error = Some(error));
            sleep(pause).await;
        }
        info!(
            worker_id = %machine.worker_id,
            instance_id = %instance.id,
            "a rented machine is gone"
        );
        self.machine_gone(&machine);
    }

    async fn ask_provider_to_delete(
        &self,
        machine: &CloudMachine,
        instance: &Instance,
    ) -> Result<()> {
        let (provider, handle) = machine.at_provider(instance).await?;
        let answer = provider.terminate(&handle).await?;
        ensure!(
            answer == Termination::Accepted
                || instance.known_since.elapsed() >= self.timing.settling,
            "the provider doesn't know the machine, but may only not have found it yet"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_workers_have_a_minute_unless_the_setting_says_otherwise() {
        let window = |setting: Option<&str>| reconnect_window(setting.map(str::to_string));
        assert_eq!(window(None), Duration::from_secs(60));
        assert_eq!(window(Some("a while")), Duration::from_secs(60));
        assert_eq!(window(Some("15")), Duration::from_secs(15));
        assert_eq!(window(Some("0")), Duration::ZERO);
    }

    #[test]
    fn two_answers_in_a_row_say_that_a_machine_has_ended() {
        use InstanceState::*;
        // After which answer a machine has ended, if at all
        let end = |settled: bool, answers: &[InstanceState]| {
            let mut so_far = Answers::default();
            let ended = |state: &InstanceState| so_far.add(*state, settled);
            answers.iter().position(ended).map(|index| index + 1)
        };
        for (answers, new, settled) in [
            (&[Terminated, Terminated, Terminated][..], Some(2), Some(2)),
            (&[Running, NotFound, NotFound], Some(3), Some(3)),
            (&[Terminated, NotFound], Some(2), Some(2)),
            (&[NotFound, Terminated, NotFound], Some(3), Some(2)),
            // The provider may not have found a new machine yet
            (&[NotFound, NotFound, NotFound, Pending], None, Some(2)),
            (&[NotFound, Running, NotFound, Running], None, None),
            (&[Terminated, Running, Terminated, Pending], None, None),
            // An answer that says nothing doesn't count
            (&[Terminated, Unknown, Terminated], Some(3), Some(3)),
            (&[Unknown, Unknown, NotFound, NotFound], None, Some(4)),
        ] {
            assert_eq!(end(false, answers), new, "new: {answers:?}");
            assert_eq!(end(true, answers), settled, "settled: {answers:?}");
        }
    }

    #[test]
    fn a_new_machine_is_asked_about_every_ten_seconds_or_less_often_after_failures() {
        let timing = MachineTiming::from_env();
        assert_eq!(timing.first_question, Duration::from_secs(2));
        assert_eq!(timing.question_pause, Duration::from_secs(10));
        let pause = |failures| {
            pause_after(failures, timing.question_pause, LONGEST_QUESTION_PAUSE).as_secs()
        };
        let pauses: Vec<u64> = (1..=6).map(pause).collect();
        assert_eq!(pauses, [10, 20, 40, 60, 60, 60]);
    }

    #[test]
    fn the_pauses_between_deletions_grow_to_five_minutes() {
        let first = MachineTiming::from_env().deletion_pause;
        let pause = |failures| pause_after(failures, first, LONGEST_DELETION_PAUSE).as_secs();
        let pauses: Vec<u64> = (1..=8).map(pause).collect();
        assert_eq!(pauses, [5, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(pause(u32::MAX), 300);
    }
}
