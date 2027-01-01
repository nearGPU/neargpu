//! Plays a cloud provider, the Control Plane and the workers on rented machines, and checks that the
//! Gateway never loses track of a machine.

use crate::{
    coordinator::{MachineTiming, WarmWorker},
    standby_engine_tests::{
        KILLED, Node, PATIENCE, TestGateway, control_plane_with, deployment_on, finished, serve,
    },
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Form, Path, Request},
    http::StatusCode,
    middleware::{Next, from_fn},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use neargpu_protocol::{
    NodeRegistrationRequest, NodeToGatewayFrame, ProviderKind, ProviderRecord,
    WorkerBootstrapPayload,
};
use neargpu_provisioner::aws_ec2::decode_bootstrap_from_user_data_bytes;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    future::pending,
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep},
};

/// The WebSocket status code that tells a worker to end.
const REFUSED: u16 = 1008;
/// The one that tells a worker to try again later.
const NOT_YET: u16 = 1013;
/// The address of a worker that no test sends a request to.
const NOWHERE: &str = "http://127.0.0.1:1";

pub(crate) type Answer = Arc<dyn Fn() -> Response + Send + Sync>;

/// What the provider and the Control Plane have got to see, and how they are to answer.
#[derive(Default)]
pub(crate) struct Outside {
    /// What each machine was started with, or would have been if the provider had not refused the order.
    /// The machine of the first order is called `pod-1`.
    machines: Vec<WorkerBootstrapPayload>,
    /// The provider and the instance type of each order, such as `cloud: gpu`
    orders: Vec<String>,
    /// The container image that each machine was started from
    images: Vec<String>,
    /// The provider creates machines, but doesn't answer as long as this is set
    provider_is_slow: bool,
    /// The orders that a provider doesn't accept, such as `cloud: gpu`, and the status of its answer
    refusals: BTreeMap<&'static str, u16>,
    /// What the provider says about every machine, instead of that it runs
    about_machines: Option<Answer>,
    /// How often the provider was asked about a machine since a test has last changed its answer
    questions: usize,
    /// Each time that the provider was asked to delete a machine: which one, and whether the Control
    /// Plane still had its lease
    deletions: Vec<(String, bool)>,
    /// What the provider answers when it is to delete a machine, instead of accepting that
    deletion_answer: Option<StatusCode>,
    /// The machine for which the provider doesn't even answer that
    silent_about: Option<String>,
    /// The leases at the Control Plane, by worker ID
    leases: BTreeMap<String, Value>,
    /// How many more leases the Control Plane refuses
    refuse_leases: usize,
    /// How many times the Control Plane was asked for the leases
    lists: usize,
    /// The Control Plane cannot say which leases it has
    leases_unreadable: bool,
    /// The Control Plane cannot decrypt the credentials of the provider
    credentials_unreadable: bool,
    /// The address of each question about a deployment, or about anything else that a Gateway does not ask
    /// all the time
    pub(crate) lookups: Vec<String>,
    /// What the Control Plane waits for before it answers the next question about a deployment
    pub(crate) deployment_waits_for: Option<oneshot::Receiver<()>>,
    /// The Control Plane takes every name for `model-1`, and every provider for `cloud`
    pub(crate) mixes_names_up: bool,
    /// The Control Plane cannot answer questions about deployments
    deployments_unreadable: bool,
    /// What the Control Plane answers instead, if the path of a request begins like this
    pub(crate) instead: Option<(&'static str, Answer)>,
    /// How many machines a model can have side by side, at least one
    replicas: u32,
    /// The instance types of the deployment in their order. Without any here, there is only `gpu`.
    instance_types: Vec<&'static str>,
    /// What kind of provider the deployment has besides `cloud`, if any. It is called `other`.
    fallback: Option<ProviderKind>,
}

/// A provider whose API is at this address.
fn provider_at(address: SocketAddr, id: &str, kind: ProviderKind) -> ProviderRecord {
    ProviderRecord {
        id: id.to_string(),
        name: id.to_string(),
        kind,
        endpoint_url: Some(format!("http://{address}")),
        region: "us-east-1".to_string(),
        credentials: None,
        s3_endpoint_url: None,
    }
}

/// A lease that an earlier run of the Gateway has left behind.
fn leftover(worker_id: &str, address: &str) -> Value {
    json!({
        "workerId": worker_id,
        "deploymentId": "dep-1",
        "modelId": "model-1",
        "providerId": "cloud",
        "providerInstanceId": format!("pod-of-{worker_id}"),
        "inferenceBaseUrl": address,
        "engine": "mlx",
        "idleTimeoutSec": 300,
    })
}

fn with_leases<const N: usize>(leases: [Value; N]) -> Outside {
    let by_worker = |lease: Value| (lease["workerId"].as_str().unwrap().to_string(), lease);
    Outside {
        leases: leases.map(by_worker).into(),
        ..Outside::default()
    }
}

/// Plays a worker of an earlier run that still answers, and returns its address.
async fn survivor() -> String {
    let worker = Router::new()
        .route("/health", get(async || StatusCode::OK))
        .route("/v1/chat/completions", post(async || Json(json!({}))));
    format!("http://{}", serve(worker).await)
}

/// Where the Gateway reaches the worker of a machine that has joined through a tunnel.
fn tunnel_to(machine: &WorkerBootstrapPayload) -> String {
    format!("tunnel://{}", machine.worker_id.as_ref().unwrap())
}

/// What the worker of a machine says about itself when it joins or returns.
fn introduction(machine: &WorkerBootstrapPayload) -> NodeRegistrationRequest {
    NodeRegistrationRequest {
        worker_id: machine.worker_id.clone().unwrap(),
        provider_instance_id: "local-1".to_string(),
        deployment_id: machine.deployment_id.clone(),
        model_id: machine.model_id.clone(),
        inference_base_url: "tunnel://".to_string(),
        join_token: machine.join_token.clone(),
    }
}

/// What RunPod says about a pod in this state after so many restarts.
fn pod(state: &str, restarts: u32, exit_code: Option<i32>) -> Json<Value> {
    Json(json!({
        "id": "pod",
        "status": state,
        "restarts": {
            "policy": "ON_FAILURE",
            "max": 3,
            "terminateOnExit": true,
            "count": restarts,
            "lastExitCode": exit_code,
        },
    }))
}

/// What EC2 says about an instance in this state.
fn instance(state: &str, reason: &str) -> String {
    format!(
        "<DescribeInstancesResponse><reservationSet><item><instancesSet><item>\
         <instanceState><name>{state}</name></instanceState>\
         <stateReason><message>{reason}</message></stateReason>\
         </item></instancesSet></item></reservationSet></DescribeInstancesResponse>"
    )
}

/// A call to delete a machine that still had its lease.
fn recorded(instance_id: &str) -> (String, bool) {
    (instance_id.to_string(), true)
}

/// What has not worked with an instance type at `cloud`, as the fleet shows it.
fn attempt(instance_type: &str, reason: &str) -> Value {
    json!({
        "modelId": "model-1",
        "providerId": "cloud",
        "providerKind": "runpod",
        "instanceType": instance_type,
        "reason": reason,
    })
}

/// An order that `cloud` has refused, as the fleet shows it.
fn refused(instance_type: &str, status: &str) -> Value {
    attempt(
        instance_type,
        &format!("{status}: no capacity for account-1"),
    )
}

/// Why a machine was given up whose worker had not reported anything.
fn without_report(reason: &str, machine: &WorkerBootstrapPayload) -> String {
    let address = &machine.gateway_control_url;
    format!("{reason}. The worker has reported nothing to {address}")
}

/// The failed attempts that the fleet shows, without their age.
fn failed_attempts(fleet: &Value) -> Vec<Value> {
    let mut attempts = fleet["failedAttempts"].as_array().unwrap().clone();
    for attempt in &mut attempts {
        let age = attempt.as_object_mut().unwrap().remove("agoMs").unwrap();
        assert!(age.as_u64().unwrap() < 60_000, "{age}");
    }
    attempts
}

pub(crate) struct Cloud {
    pub(crate) gateway: TestGateway,
    outside: Arc<Mutex<Outside>>,
}

thread_local! {
    /// What was logged on this thread
    static LOGGED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// What the Gateway has logged. A test and its Gateway share one thread, on which no other test runs.
pub(crate) struct Log;

struct LogWriter;

impl io::Write for LogWriter {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        LOGGED.with_borrow_mut(|logged| logged.write(text))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// All tests share one subscriber. `tracing` asks only once whether anybody wants a line. If each test
    /// had its own subscriber, a thread without one could be asked, and the line would be lost for all.
    pub(crate) fn of_this_test() -> Self {
        static SUBSCRIBER: Once = Once::new();
        SUBSCRIBER.call_once(|| {
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(|| LogWriter)
                .init();
        });
        LOGGED.with_borrow_mut(Vec::clear);
        Self
    }

    pub(crate) fn text(&self) -> String {
        LOGGED.with_borrow(|logged| String::from_utf8(logged.clone()).unwrap())
    }
}

/// The Gateway's own times, but with short pauses.
fn quick() -> MachineTiming {
    MachineTiming {
        first_question: Duration::from_millis(10),
        question_pause: Duration::from_millis(50),
        lease_pause: Duration::from_millis(50),
        deletion_pause: Duration::from_millis(50),
        second_look: Duration::from_millis(50),
        ..MachineTiming::from_env()
    }
}

impl Cloud {
    pub(crate) async fn start() -> Self {
        Self::start_with(Outside::default(), quick()).await
    }

    async fn start_with(outside: Outside, timing: MachineTiming) -> Self {
        let replicas = outside.replicas.max(1);
        let types = outside.instance_types.iter().map(|name| name.to_string());
        let mut types: Vec<String> = types.collect();
        let fallback = outside.fallback.clone();
        let outside = Arc::new(Mutex::new(outside));
        let address = serve(runpod("cloud", &outside)).await;
        let record = provider_at(address, "cloud", ProviderKind::Runpod);
        let mut topology = deployment_on(record.clone());
        topology.deployment.max_replicas = replicas;
        if !types.is_empty() {
            topology.deployment.instance_type = types.remove(0);
            topology.deployment.fallback_instance_types = types;
        }
        if let Some(kind) = fallback {
            let api = match kind {
                ProviderKind::AwsEc2 => ec2("other", &outside),
                ProviderKind::Openstack => openstack("other", &outside),
                _ => runpod("other", &outside),
            };
            topology.fallback_providers = vec![provider_at(serve(api).await, "other", kind)];
        }
        let usual_answer = topology.clone();
        let control_plane = control_plane_with(topology).merge(lease_routes(&outside, record));
        let asked = Arc::clone(&outside);
        let control_plane = control_plane.layer(from_fn(move |request: Request, next: Next| {
            let (asked, usual_answer) = (Arc::clone(&asked), usual_answer.clone());
            async move {
                let instead = asked.lock().unwrap().instead.clone();
                if let Some((path, answer)) = instead
                    && request.uri().path().starts_with(path)
                {
                    return answer();
                }
                let usual = [
                    "/internal/verify-key",
                    "/internal/leases",
                    "/internal/usage",
                ];
                if !usual
                    .iter()
                    .any(|path| request.uri().path().starts_with(path))
                {
                    let wait = {
                        let mut outside = asked.lock().unwrap();
                        outside.lookups.push(request.uri().to_string());
                        outside.deployment_waits_for.take()
                    };
                    if let Some(wait) = wait {
                        wait.await.unwrap();
                    }
                    let outside = asked.lock().unwrap();
                    if outside.deployments_unreadable {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    if outside.mixes_names_up {
                        return Json(usual_answer).into_response();
                    }
                }
                next.run(request).await
            }
        }));
        Self {
            gateway: TestGateway::with_control_plane(control_plane, timing).await,
            outside,
        }
    }

    pub(crate) fn set(&self, change: impl FnOnce(&mut Outside)) {
        change(&mut self.outside.lock().unwrap());
    }

    /// From now on, the Control Plane answers every request whose path begins like this in this way.
    pub(crate) fn answer_at<R: IntoResponse>(
        &self,
        path: &'static str,
        answer: impl Fn() -> R + Send + Sync + 'static,
    ) {
        let answer = Arc::new(move || answer().into_response());
        self.set(|outside| outside.instead = Some((path, answer)));
    }

    /// From now on, the provider says this about every machine.
    fn say<R: IntoResponse>(&self, answer: impl Fn() -> R + Send + Sync + 'static) {
        let answer = Arc::new(move || answer().into_response());
        self.set(|outside| {
            outside.about_machines = Some(answer);
            outside.questions = 0;
        });
    }

    /// Waits until the provider has said so many times what it is to say now.
    async fn said(&self, count: usize) {
        self.find(&format!("{count} questions about machines"), |outside| {
            (outside.questions >= count).then_some(())
        })
        .await;
    }

    /// Looks at the provider and the Control Plane until there is something to find.
    async fn find<T>(&self, what: &str, look: impl Fn(&Outside) -> Option<T>) -> T {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(found) = look(&self.outside.lock().unwrap()) {
                return found;
            }
            assert!(Instant::now() < deadline, "not found: {what}");
            sleep(Duration::from_millis(10)).await;
        }
    }

    pub(crate) fn orders(&self) -> Vec<String> {
        self.outside.lock().unwrap().orders.clone()
    }

    pub(crate) fn lookups(&self) -> Vec<String> {
        self.outside.lock().unwrap().lookups.clone()
    }

    /// Waits until `pod-<number>` was ordered, and returns what it is to start with.
    pub(crate) async fn machine(&self, number: usize) -> WorkerBootstrapPayload {
        let what = format!("pod-{number}");
        self.find(&what, |outside| outside.machines.get(number - 1).cloned())
            .await
    }

    /// Waits until the Control Plane has a lease for the machine with this address.
    pub(crate) async fn lease(&self, machine: &WorkerBootstrapPayload, address: &str) -> Value {
        let worker_id = machine.worker_id.as_ref().unwrap();
        let what = format!("a lease of {worker_id} with the address '{address}'");
        self.find(&what, |outside| {
            let lease = outside.leases.get(worker_id)?;
            (lease["inferenceBaseUrl"] == address).then(|| lease.clone())
        })
        .await
    }

    /// Waits until the Control Plane has no lease for the machine any more.
    async fn lease_gone(&self, machine: &WorkerBootstrapPayload) {
        let worker_id = machine.worker_id.as_ref().unwrap();
        self.find(&format!("the end of the lease of {worker_id}"), |outside| {
            (!outside.leases.contains_key(worker_id)).then_some(())
        })
        .await;
    }

    async fn no_leases(&self) {
        self.find("the end of all leases", |outside| {
            outside.leases.is_empty().then_some(())
        })
        .await;
    }

    /// Waits until the Gateway has asked so many times for the leases.
    pub(crate) async fn listed(&self, count: usize) {
        self.find(&format!("{count} lists of leases"), |outside| {
            (outside.lists >= count).then_some(())
        })
        .await;
    }

    /// Waits until the Control Plane was asked about a deployment and holds its answer back.
    pub(crate) async fn lookup_waits(&self) {
        self.find("a question about the deployment", |outside| {
            outside.deployment_waits_for.is_none().then_some(())
        })
        .await;
    }

    /// Reads the leases while the Gateway waits for the deployment of a machine that it wants to rent.
    async fn read_leases_during_a_start(&self, deployment: oneshot::Sender<()>) {
        self.lookup_waits().await;
        let coordinator = &self.gateway.coordinator;
        assert_eq!(coordinator.reconcile_persisted_leases().await.unwrap(), 0);
        deployment.send(()).unwrap();
    }

    /// Waits until the provider was asked so many times to delete a machine, and returns every time.
    async fn deletions(&self, count: usize) -> Vec<(String, bool)> {
        self.find(&format!("{count} deletions"), |outside| {
            (outside.deletions.len() >= count).then(|| outside.deletions.clone())
        })
        .await
    }

    /// Rents a machine for a model and connects its worker.
    pub(crate) async fn warm_worker(
        &self,
        model_id: &'static str,
    ) -> (WorkerBootstrapPayload, Node) {
        let number = self.outside.lock().unwrap().machines.len() + 1;
        let coordinator = Arc::clone(&self.gateway.coordinator);
        let request = tokio::spawn(async move { coordinator.acquire_worker(model_id, 0).await });
        let machine = self.machine(number).await;
        let worker = self.join(&machine).await;
        request.await.unwrap().unwrap();
        (machine, worker)
    }

    /// What the Gateway keeps about the connected worker of a model.
    async fn warm(&self, model_id: &str) -> Arc<WarmWorker> {
        let coordinator = &self.gateway.coordinator;
        let lease = coordinator.acquire_worker(model_id, 0).await.unwrap();
        Arc::clone(&lease.worker)
    }

    /// Lets the worker of a model look as if its last request had been long ago.
    async fn let_idle(&self, model_id: &str) {
        let worker = self.warm(model_id).await;
        worker.last_active_ms.store(0, Ordering::SeqCst);
    }

    /// Waits until the Gateway keeps something about these names alone.
    pub(crate) async fn until_remembered(&self, names: &[&str]) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let remembered = self.gateway.coordinator.remembered_names().await;
            if remembered == names {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "not {names:?}: {:?}",
                &remembered[..remembered.len().min(9)]
            );
            sleep(Duration::from_millis(10)).await;
        }
    }

    /// Waits until the fleet shows a single rented machine in this state, and returns all that it says.
    async fn shown(&self, state: &str) -> Value {
        self.all_shown(&[state]).await.remove(0)
    }

    /// Waits until the fleet shows rented machines in these states, by their IDs at the provider.
    async fn all_shown(&self, states: &[&str]) -> Vec<Value> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let machines = self.fleet().await["cloudMachines"].take();
            let Value::Array(machines) = machines else {
                panic!("no list of machines");
            };
            if machines.iter().map(|machine| &machine["state"]).eq(states) {
                return machines;
            }
            assert!(Instant::now() < deadline, "not {states:?}: {machines:?}");
            sleep(Duration::from_millis(10)).await;
        }
    }

    /// Waits until the fleet shows so many failed attempts, and returns them without their age.
    async fn failed(&self, count: usize) -> Vec<Value> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let attempts = failed_attempts(&self.fleet().await);
            if attempts.len() == count {
                return attempts;
            }
            assert!(Instant::now() < deadline, "not {count}: {attempts:?}");
            sleep(Duration::from_millis(10)).await;
        }
    }

    async fn fleet(&self) -> Value {
        let answer = reqwest::Client::new()
            .get(format!("http://{}/internal/fleet", self.gateway.address))
            .header("x-cluster-token", "cluster-token")
            .send()
            .await;
        answer.unwrap().json().await.unwrap()
    }

    /// Connects the worker of a machine, for the first time or once more.
    pub(crate) async fn join(&self, machine: &WorkerBootstrapPayload) -> Node {
        self.join_as(introduction(machine)).await
    }

    /// Says as the worker of a machine why its start has failed, and returns the status of the answer.
    async fn report(&self, machine: &WorkerBootstrapPayload, reason: &str) -> StatusCode {
        let report = json!({ "joinToken": machine.join_token, "reason": reason });
        self.send_report(Some("cluster-token"), report.to_string())
            .await
    }

    async fn send_report(&self, cluster_token: Option<&str>, report: String) -> StatusCode {
        let address = self.gateway.address;
        let request = reqwest::Client::new()
            .post(format!("http://{address}/internal/nodes/start-failed"))
            .header("content-type", "application/json")
            .body(report);
        let request = match cluster_token {
            Some(token) => request.header("x-cluster-token", token),
            None => request,
        };
        request.send().await.unwrap().status()
    }

    /// Registers a worker with an address of its own, and returns the status of the answer.
    pub(crate) async fn register(
        &self,
        machine: &WorkerBootstrapPayload,
        address: &str,
    ) -> StatusCode {
        let registration = NodeRegistrationRequest {
            inference_base_url: address.to_string(),
            ..introduction(machine)
        };
        let answer = reqwest::Client::new()
            .post(format!(
                "http://{}/internal/nodes/register",
                self.gateway.address
            ))
            .header("x-cluster-token", "cluster-token")
            .json(&registration)
            .send()
            .await;
        answer.unwrap().status()
    }

    /// Connects a worker that has no machine here.
    async fn stranger(&self) -> Node {
        self.join_as(NodeRegistrationRequest {
            worker_id: "wrk-stranger".to_string(),
            provider_instance_id: "local-1".to_string(),
            deployment_id: "dep-1".to_string(),
            model_id: "model-1".to_string(),
            inference_base_url: "tunnel://".to_string(),
            join_token: "a-token-from-elsewhere".to_string(),
        })
        .await
    }

    async fn join_as(&self, registration: NodeRegistrationRequest) -> Node {
        let mut worker = self.gateway.connect().await;
        worker
            .send(NodeToGatewayFrame::EphemeralHello { registration })
            .await;
        worker
    }
}

/// Notes an order and decides about it. Returns the ID of the new machine, or the status with which the
/// provider refuses the order.
async fn take_order(
    outside: &Mutex<Outside>,
    provider: &str,
    instance_type: &str,
    bootstrap: WorkerBootstrapPayload,
) -> Result<String, StatusCode> {
    let order = format!("{provider}: {instance_type}");
    let id = {
        let mut outside = outside.lock().unwrap();
        outside.orders.push(order.clone());
        outside.machines.push(bootstrap);
        format!("pod-{}", outside.machines.len())
    };
    while outside.lock().unwrap().provider_is_slow {
        sleep(Duration::from_millis(10)).await;
    }
    match outside.lock().unwrap().refusals.get(order.as_str()) {
        Some(status) => Err(StatusCode::from_u16(*status).unwrap()),
        None => Ok(id),
    }
}

/// What the provider says about a machine. Without other words from the test, it runs.
fn describe_machine(outside: &Mutex<Outside>, running: impl IntoResponse) -> Response {
    let answer = {
        let mut outside = outside.lock().unwrap();
        outside.questions += 1;
        outside.about_machines.clone()
    };
    answer.map_or_else(|| running.into_response(), |answer| answer())
}

/// Notes that a machine is to be deleted, and returns the status of the answer.
async fn delete_machine(outside: &Mutex<Outside>, id: &str) -> StatusCode {
    let answer = {
        let mut outside = outside.lock().unwrap();
        let mut leases = outside.leases.values();
        let recorded = leases.any(|lease| lease["providerInstanceId"] == *id);
        outside.deletions.push((id.to_string(), recorded));
        let silent = outside.silent_about.as_deref() == Some(id);
        let answer = outside.deletion_answer.unwrap_or(StatusCode::NO_CONTENT);
        (!silent).then_some(answer)
    };
    match answer {
        Some(status) => status,
        None => pending().await,
    }
}

/// Plays EC2.
fn ec2(name: &'static str, outside: &Arc<Mutex<Outside>>) -> Router {
    let outside = Arc::clone(outside);
    let calls = async move |Form(call): Form<HashMap<String, String>>| match call["Action"].as_str()
    {
        "RunInstances" => {
            let script = BASE64.decode(&call["UserData"]).unwrap();
            let bootstrap = decode_bootstrap_from_user_data_bytes(&script).unwrap();
            match take_order(&outside, name, &call["InstanceType"], bootstrap).await {
                Ok(id) => format!(
                    "<RunInstancesResponse><instancesSet><item><instanceId>{id}</instanceId>\
                         </item></instancesSet></RunInstancesResponse>"
                )
                .into_response(),
                Err(status) => {
                    let error = "<Response><Errors><Error><Code>InvalidParameterValue</Code>\
                                     <Message>no such type</Message></Error></Errors></Response>";
                    (status, error).into_response()
                }
            }
        }
        "DescribeInstances" => describe_machine(&outside, instance("running", "")),
        "TerminateInstances" => {
            delete_machine(&outside, &call["InstanceId.1"]).await;
            "<TerminateInstancesResponse/>".into_response()
        }
        other => panic!("{other}"),
    };
    Router::new().route("/", post(calls))
}

/// Plays OpenStack.
fn openstack(name: &'static str, outside: &Arc<Mutex<Outside>>) -> Router {
    let (created, asked, deleted) = (
        Arc::clone(outside),
        Arc::clone(outside),
        Arc::clone(outside),
    );
    let create = async move |Json(order): Json<Value>| {
        let server = &order["server"];
        let bootstrap = BASE64.decode(server["user_data"].as_str().unwrap());
        let bootstrap = serde_json::from_slice(&bootstrap.unwrap()).unwrap();
        let flavor = server["flavorRef"].as_str().unwrap();
        match take_order(&created, name, flavor, bootstrap).await {
            Ok(id) => Json(json!({ "server": { "id": id } })).into_response(),
            Err(status) => status.into_response(),
        }
    };
    let describe =
        async move || describe_machine(&asked, Json(json!({ "server": { "status": "ACTIVE" } })));
    let delete = async move |Path(id): Path<String>| delete_machine(&deleted, &id).await;
    Router::new()
        .route("/servers", post(create))
        .route("/servers/{id}", get(describe).delete(delete))
}

/// Plays RunPod.
fn runpod(name: &'static str, outside: &Arc<Mutex<Outside>>) -> Router {
    let (created, asked, deleted) = (
        Arc::clone(outside),
        Arc::clone(outside),
        Arc::clone(outside),
    );
    Router::new()
        .route(
            "/pods",
            post(async move |Json(pod): Json<Value>| {
                let image = pod["image"].as_str().unwrap().to_string();
                created.lock().unwrap().images.push(image);
                let bootstrap = pod["env"]["WORKER_BOOTSTRAP_JSON"].as_str().unwrap();
                let bootstrap = serde_json::from_str(bootstrap).unwrap();
                let gpu = pod["gpu"]["id"].as_str().unwrap();
                match take_order(&created, name, gpu, bootstrap).await {
                    Ok(id) => (StatusCode::CREATED, Json(json!({ "id": id }))),
                    Err(status) => {
                        let reason = json!({ "detail": "no capacity for account-1" });
                        (status, Json(reason))
                    }
                }
            }),
        )
        .route(
            "/pods/{id}",
            get(async move || describe_machine(&asked, pod("RUNNING", 0, None)))
                .delete(async move |Path(id): Path<String>| delete_machine(&deleted, &id).await),
        )
}

fn lease_routes(outside: &Arc<Mutex<Outside>>, provider: ProviderRecord) -> Router {
    let (listed, written, deleted) = (
        Arc::clone(outside),
        Arc::clone(outside),
        Arc::clone(outside),
    );
    Router::new()
        .route(
            "/internal/leases",
            get(async move || {
                let mut outside = listed.lock().unwrap();
                outside.lists += 1;
                if outside.leases_unreadable {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(Value::Null));
                }
                let mut leases: Vec<Value> = outside.leases.values().cloned().collect();
                for lease in &mut leases {
                    lease["provider"] =
                        json!((!outside.credentials_unreadable).then_some(&provider));
                }
                (StatusCode::OK, Json(json!({ "leases": leases })))
            })
            .post(async move |Json(lease): Json<Value>| {
                let mut outside = written.lock().unwrap();
                if outside.refuse_leases > 0 {
                    outside.refuse_leases -= 1;
                    return StatusCode::SERVICE_UNAVAILABLE;
                }
                let worker_id = lease["workerId"].as_str().unwrap().to_string();
                outside.leases.insert(worker_id, lease);
                StatusCode::CREATED
            }),
        )
        .route(
            "/internal/leases/{worker_id}",
            delete(async move |Path(worker_id): Path<String>| {
                deleted.lock().unwrap().leases.remove(&worker_id);
                StatusCode::OK
            }),
        )
}

#[tokio::test]
async fn a_machine_is_recorded_as_soon_as_it_exists() {
    let cloud = Cloud::start().await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    let worker_id = machine.worker_id.clone().expect("no worker ID");
    assert_eq!(machine.idle_timeout_sec, Some(300));

    // Nobody has joined yet
    let mut expected = json!({
        "workerId": worker_id,
        "deploymentId": "dep-1",
        "modelId": "model-1",
        "providerId": "cloud",
        "providerInstanceId": "pod-1",
        "inferenceBaseUrl": "",
        "joinTokenHash": format!("{:x}", Sha256::digest(&machine.join_token)),
        "engine": "mlx",
        "idleTimeoutSec": 300,
    });
    assert_eq!(cloud.lease(&machine, "").await, expected);

    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    let address = tunnel_to(&machine);
    expected["inferenceBaseUrl"] = json!(address);
    assert_eq!(cloud.lease(&machine, &address).await, expected);
}

/// Run it with `WORKER_CONTAINER_IMAGE` as well: then the provider is asked for that image.
#[tokio::test]
async fn a_machine_starts_from_the_worker_image_of_this_version() {
    let cloud = Cloud::start().await;
    let _reply = cloud.gateway.ask(false);
    cloud.machine(1).await;
    let expected = std::env::var("WORKER_CONTAINER_IMAGE").unwrap_or_else(|_| {
        let version = env!("CARGO_PKG_VERSION");
        format!("ghcr.io/neargpu/worker-cuda:{version}")
    });
    assert_eq!(cloud.outside.lock().unwrap().images, [expected]);
}

#[tokio::test]
async fn a_lease_that_the_control_plane_refuses_is_written_again() {
    let cloud = Cloud::start().await;
    cloud.set(|outside| outside.refuse_leases = 2);
    let _reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    cloud.lease(&machine, "").await;
}

#[tokio::test]
async fn a_worker_can_join_before_the_provider_has_answered() {
    let cloud = Cloud::start().await;
    cloud.set(|outside| outside.provider_is_slow = true);
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);

    // The Gateway learns only now which machine that is
    assert!(cloud.outside.lock().unwrap().leases.is_empty());
    cloud.set(|outside| outside.provider_is_slow = false);
    let lease = cloud.lease(&machine, &tunnel_to(&machine)).await;
    assert_eq!(lease["providerInstanceId"], "pod-1");
}

#[tokio::test]
async fn a_worker_on_a_machine_without_an_id_gets_no_more_requests() {
    let cloud = Cloud::start().await;
    cloud.set(|outside| outside.provider_is_slow = true);
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);

    cloud.set(|outside| {
        outside.refusals = [("cloud: gpu", 400)].into();
        outside.provider_is_slow = false;
    });
    let deadline = Instant::now() + PATIENCE;
    while cloud.gateway.is_warm().await {
        assert!(Instant::now() < deadline, "the worker is still in use");
        sleep(Duration::from_millis(10)).await;
    }
    // Nobody can delete its machine, so the worker has to end by itself
    assert_eq!(worker.closed().await, Some(REFUSED));
    // The next request asks for a machine of its own
    let (status, body) = finished(cloud.gateway.ask(false)).await;
    assert_eq!(status, 503, "{body}");
    cloud.machine(2).await;
}

#[tokio::test]
async fn the_cleanup_at_startup_spares_the_machines_of_this_run() {
    let cloud = Cloud::start().await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    cloud.lease(&machine, "").await;
    // As if the Control Plane had answered the Gateway's first question only now
    let coordinator = &cloud.gateway.coordinator;
    coordinator.reconcile_persisted_leases().await.unwrap();
    assert!(cloud.outside.lock().unwrap().deletions.is_empty());

    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
}

#[tokio::test]
async fn the_gateway_goes_by_its_own_records_when_a_worker_joins() {
    let cloud = Cloud::start().await;
    let mut reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    // When it joins, and when it returns
    for _ in 0..2 {
        let mut worker = cloud
            .join_as(NodeRegistrationRequest {
                worker_id: "another-worker".to_string(),
                provider_instance_id: "another-machine".to_string(),
                deployment_id: "another-deployment".to_string(),
                model_id: "another-model".to_string(),
                inference_base_url: "tunnel://another-worker".to_string(),
                join_token: machine.join_token.clone(),
            })
            .await;
        worker.answer_request().await;
        assert_eq!(finished(reply).await.0, 200);

        let fleet = cloud.gateway.coordinator.fleet_snapshot().await;
        let [listed] = fleet.as_slice() else {
            panic!("{} workers", fleet.len());
        };
        assert_eq!(Some(&listed.worker_id), machine.worker_id.as_ref());
        assert_eq!(listed.model_id, "model-1");
        assert_eq!(listed.provider_instance_id, "pod-1");
        assert_eq!(listed.inference_base_url, tunnel_to(&machine));

        drop(worker);
        cloud.shown("reconnecting").await;
        reply = cloud.gateway.ask(false);
    }
}

#[tokio::test]
async fn an_idle_machine_is_deleted_until_the_provider_confirms_it() {
    let cloud = Cloud::start().await;
    cloud.set(|outside| outside.deletion_answer = Some(StatusCode::INTERNAL_SERVER_ERROR));
    let (machine, mut worker) = cloud.warm_worker("model-1").await;
    cloud.let_idle("model-1").await;

    // The worker ends in any case, and on some providers that ends its machine too
    assert_eq!(worker.closed().await, Some(REFUSED));
    assert!(!cloud.gateway.is_warm().await);
    let refused = cloud.deletions(2).await;
    assert!(refused.iter().all(|call| *call == recorded("pod-1")));

    cloud.set(|outside| outside.deletion_answer = None);
    cloud.lease_gone(&machine).await;
}

#[tokio::test]
async fn a_machine_whose_worker_never_joins_is_deleted_until_the_provider_confirms_it() {
    let timing = MachineTiming {
        join: Duration::from_millis(100),
        ..quick()
    };
    let outside = Outside {
        deletion_answer: Some(StatusCode::INTERNAL_SERVER_ERROR),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, timing).await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    let (status, body) = finished(reply).await;
    assert_eq!(status, 503, "{body}");
    let too_late = "the worker has not joined within 0 seconds";
    assert!(
        body.contains(&format!("'cloud' (runpod), 'gpu': {too_late}.")),
        "{body}"
    );
    let reason = without_report(too_late, &machine);
    assert_eq!(cloud.failed(1).await, [attempt("gpu", &reason)]);
    assert_eq!(cloud.deletions(2).await[1], recorded("pod-1"));

    // Too late
    let mut worker = cloud.join(&machine).await;
    assert_eq!(worker.closed().await, Some(REFUSED));
    assert!(!cloud.gateway.is_warm().await);

    cloud.set(|outside| outside.deletion_answer = None);
    cloud.lease_gone(&machine).await;
}

#[tokio::test]
async fn a_start_fails_as_soon_as_its_machine_has_ended() {
    let log = Log::of_this_test();
    let outside = Outside {
        instance_types: vec!["gpu-a", "gpu-b"],
        refusals: [("cloud: gpu-a", 400)].into(),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(2).await;
    // RunPod has started the worker again three times, and then it deletes the pod
    cloud.say(|| pod("RUNNING", 3, Some(1)));
    cloud.said(3).await;
    assert!(!reply.is_finished());
    cloud.say(|| StatusCode::NOT_FOUND);
    let (status, body) = finished(reply).await;
    assert_eq!(status, 503, "{body}");
    let ended = "the machine has ended before its worker had joined";
    for attempt in [
        "'gpu-a': 400 Bad Request; ",
        &format!("'gpu-b': {ended}. The"),
    ] {
        assert!(body.contains(attempt), "{attempt} is not in {body}");
    }

    // The operator gets to know more, and finds it at once
    let silent = without_report(ended, &machine);
    let reason = format!("{silent}. The provider says: 3 restarts, last exit code 1");
    let expected = [
        refused("gpu-a", "400 Bad Request"),
        attempt("gpu-b", &reason),
    ];
    assert_eq!(failed_attempts(&cloud.fleet().await), expected);
    assert!(!body.contains("exit code"), "{body}");
    assert!(log.text().contains(&reason), "{}", log.text());

    // The provider is still asked to delete the machine, and its worker would be too late
    assert_eq!(cloud.deletions(1).await, [recorded("pod-2")]);
    let mut worker = cloud.join(&machine).await;
    assert_eq!(worker.closed().await, Some(REFUSED));

    // The next request starts another machine
    cloud.say(|| pod("RUNNING", 0, None));
    cloud.set(|outside| outside.refusals.clear());
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(3).await;
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    assert_eq!(failed_attempts(&cloud.fleet().await), [] as [Value; 0]);
}

#[tokio::test]
async fn a_start_fails_as_soon_as_any_provider_says_that_the_machine_has_ended() {
    let no_host = "No valid host was found.";
    let no_disk = "Client.VolumeLimitExceeded: Volume limit exceeded";
    for kind in [ProviderKind::Openstack, ProviderKind::AwsEc2] {
        let outside = Outside {
            refusals: [("cloud: gpu", 400)].into(),
            fallback: Some(kind.clone()),
            ..Outside::default()
        };
        let cloud = Cloud::start_with(outside, quick()).await;
        let reply = cloud.gateway.ask(false);
        let machine = cloud.machine(2).await;
        let says = match kind {
            ProviderKind::Openstack => {
                let fault = json!({ "status": "ERROR", "fault": { "message": no_host } });
                cloud.say(move || Json(json!({ "server": fault.clone() })));
                no_host
            }
            _ => {
                cloud.say(|| instance("terminated", no_disk));
                no_disk
            }
        };
        let (status, body) = finished(reply).await;
        assert_eq!(status, 503, "{body}");
        let ended = "the machine has ended before its worker had joined";
        let named = format!("'other' ({}), 'gpu': {ended}. The", kind.as_str());
        assert!(body.contains(&named), "{body}");
        assert!(!body.contains(says), "{body}");
        let reason = &cloud.failed(2).await[1]["reason"];
        let silent = without_report(ended, &machine);
        assert_eq!(*reason, format!("{silent}. The provider says: {says}"));
        assert_eq!(cloud.deletions(1).await, [recorded("pod-2")]);
        cloud.lease_gone(&machine).await;
    }
}

#[tokio::test]
async fn a_start_goes_on_whatever_else_the_provider_says() {
    let outside = Outside {
        // At first, it doesn't find the new machine
        about_machines: Some(Arc::new(|| StatusCode::NOT_FOUND.into_response())),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    cloud.said(4).await;
    cloud.say(|| StatusCode::INTERNAL_SERVER_ERROR);
    cloud.said(3).await;
    cloud.say(|| "<html>Who are you?</html>");
    cloud.said(3).await;
    cloud.say(|| pod("RESTING", 0, None));
    cloud.said(3).await;
    cloud.say(|| pod("PROVISIONING", 0, None));
    cloud.said(3).await;
    // The worker has failed, and RunPod starts it again
    cloud.say(|| pod("EXITED", 1, Some(1)));
    cloud.said(3).await;
    // Every other answer is out of date
    for odd in [StatusCode::NOT_FOUND, StatusCode::OK] {
        let count = AtomicUsize::new(0);
        cloud.say(move || match count.fetch_add(1, Ordering::SeqCst) % 2 {
            0 => (odd, pod("TERMINATED", 1, Some(1))),
            _ => (StatusCode::OK, pod("RUNNING", 1, Some(1))),
        });
        cloud.said(6).await;
    }
    cloud.say(|| pod("RUNNING", 1, Some(1)));
    cloud.said(2).await;
    assert!(!reply.is_finished());

    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    // Nobody asks about a machine whose worker has joined
    cloud.say(|| StatusCode::NOT_FOUND);
    sleep(Duration::from_millis(300)).await;
    cloud.set(|outside| {
        assert_eq!(outside.questions, 0);
        assert!(outside.deletions.is_empty());
    });
}

/// Otherwise a pod whose worker fails at once could be gone before RunPod was ever asked about it, and
/// "not found" would not count as its end.
#[tokio::test]
async fn a_provider_is_soon_asked_about_a_new_machine() {
    let timing = MachineTiming {
        question_pause: Duration::from_secs(3600),
        ..quick()
    };
    let cloud = Cloud::start_with(Outside::default(), timing).await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    cloud.said(1).await;
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
}

#[tokio::test]
async fn a_machine_that_the_provider_never_finds_has_ended_once_it_is_old_enough() {
    let timing = MachineTiming {
        settling: Duration::from_secs(1),
        ..quick()
    };
    let outside = Outside {
        about_machines: Some(Arc::new(|| StatusCode::NOT_FOUND.into_response())),
        deletion_answer: Some(StatusCode::NOT_FOUND),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, timing).await;
    let started = Instant::now();
    let (status, body) = finished(cloud.gateway.ask(false)).await;
    assert!(started.elapsed() >= timing.settling);
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("the machine has ended"), "{body}");
    cloud.lease_gone(&cloud.machine(1).await).await;
}

#[tokio::test]
async fn a_provider_that_says_nothing_holds_up_neither_the_worker_nor_the_time_limit() {
    let endless = || {
        Response::new(Body::from_stream(futures_util::stream::pending::<
            io::Result<Bytes>,
        >()))
    };
    let answers: [Answer; 2] = [
        Arc::new(endless),
        Arc::new(|| StatusCode::SERVICE_UNAVAILABLE.into_response()),
    ];
    for answer in answers {
        let timing = MachineTiming {
            join: Duration::from_secs(1),
            ..quick()
        };
        let outside = Outside {
            about_machines: Some(answer),
            ..Outside::default()
        };
        let cloud = Cloud::start_with(outside, timing).await;
        let reply = cloud.gateway.ask(false);
        let machine = cloud.machine(1).await;
        cloud.said(1).await;
        let mut worker = cloud.join(&machine).await;
        worker.answer_request().await;
        assert_eq!(finished(reply).await.0, 200);

        cloud.let_idle("model-1").await;
        cloud.lease_gone(&machine).await;
        cloud.set(|outside| outside.questions = 0);
        let (status, body) = finished(cloud.gateway.ask(false)).await;
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("not joined within 1 seconds"), "{body}");
        cloud.lease_gone(&cloud.machine(2).await).await;
        // After 10, 60, 160, 360 and 760 ms, and not every 50 ms
        cloud.set(|outside| assert!(outside.questions <= 5, "{}", outside.questions));
    }
}

#[tokio::test]
async fn a_worker_that_joins_at_the_last_moment_keeps_its_machine() {
    let cloud = Cloud::start().await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    cloud.lease(&machine, "").await;
    // While the Gateway is busy, first the worker asks to be let in, and then the machine seems to end
    let busy = cloud.gateway.coordinator.hold("model-1").await;
    let mut worker = cloud.join(&machine).await;
    sleep(Duration::from_millis(300)).await;
    cloud.say(|| pod("TERMINATED", 0, None));
    cloud.said(2).await;
    sleep(Duration::from_millis(300)).await;
    cloud.set(|outside| assert_eq!(outside.questions, 2));
    drop(busy);

    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    cloud.shown("ready").await;
    cloud.set(|outside| assert!(outside.deletions.is_empty()));
}

#[tokio::test]
async fn a_replica_that_ends_during_its_start_leaves_the_other_one_alone() {
    let outside = Outside {
        replicas: 2,
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let (_machine, mut worker) = cloud.warm_worker("model-1").await;
    let record = cloud.warm("model-1").await;
    for number in [2, 3] {
        record.in_flight.store(4, Ordering::SeqCst);
        cloud.warm("model-1").await;
        let second = cloud.machine(number).await;
        record.in_flight.store(0, Ordering::SeqCst);
        cloud.all_shown(&["ready", "starting"]).await;
        cloud.say(|| pod("ERROR", 0, None));
        cloud.lease_gone(&second).await;
        cloud.say(|| pod("RUNNING", 0, None));

        let ended = "the machine has ended before its worker had joined";
        let reason = without_report(ended, &second);
        assert_eq!(cloud.failed(1).await, [attempt("gpu", &reason)]);
        let reply = cloud.gateway.ask(false);
        worker.answer_request().await;
        assert_eq!(finished(reply).await.0, 200);
        cloud.shown("ready").await;
    }
}

#[tokio::test]
async fn a_worker_says_why_its_start_has_failed() {
    let log = Log::of_this_test();
    let outside = Outside {
        instance_types: vec!["gpu-a", "gpu-b"],
        refusals: [("cloud: gpu-a", 400)].into(),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(2).await;
    assert_eq!(cloud.shown("starting").await["startError"], Value::Null);

    // The provider starts the worker again after each report, so the gateway waits on
    let [broken_off, refused_key] = [
        "the download has broken off.",
        "403 Forbidden, InvalidAccessKeyId: No such key.",
    ];
    for reason in [broken_off, refused_key] {
        assert_eq!(cloud.report(&machine, reason).await, 200);
        let error = &cloud.shown("starting").await["startError"];
        assert_eq!(*error, format!("The worker has reported: {reason}"));
    }
    // A worker that has nothing to say doesn't take anything back
    assert_eq!(cloud.report(&machine, " \n").await, 200);
    cloud.say(|| pod("RUNNING", 3, Some(1)));
    cloud.said(3).await;
    let shown = cloud.shown("starting").await;
    let hints = "The worker has reported: 403 Forbidden, InvalidAccessKeyId: No such key. \
                 The provider says: 3 restarts, last exit code 1";
    assert_eq!(shown["startError"], hints);
    assert!(!reply.is_finished());

    cloud.say(|| StatusCode::NOT_FOUND);
    let (status, body) = finished(reply).await;
    assert_eq!(status, 503, "{body}");
    let ended = "the machine has ended before its worker had joined";
    let reason = format!("{ended}. {hints}");
    let expected = [
        refused("gpu-a", "400 Bad Request"),
        attempt("gpu-b", &reason),
    ];
    assert_eq!(failed_attempts(&cloud.fleet().await), expected);
    // What has gone wrong with its deletion is another matter
    let deleting = &cloud.fleet().await["cloudMachines"][0];
    assert_eq!(deleting["startError"], Value::Null);

    // Clients only get to know what has happened
    let named = format!("'gpu-b': {ended}. The operator can");
    assert!(body.contains(&named), "{body}");
    assert!(!body.contains("InvalidAccessKeyId"), "{body}");
    for line in [broken_off, refused_key, &reason] {
        assert!(log.text().contains(line), "{line}: {}", log.text());
    }
}

#[tokio::test]
async fn a_worker_can_join_after_a_failed_start() {
    let cloud = Cloud::start().await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    assert_eq!(cloud.report(&machine, "broken off").await, 200);
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    assert_eq!(cloud.shown("ready").await["startError"], Value::Null);
    assert_eq!(failed_attempts(&cloud.fleet().await), [] as [Value; 0]);

    // Nobody waits for it any more, neither now nor once the machine is being deleted
    assert_eq!(cloud.report(&machine, "too late").await, 404);
    cloud.set(|outside| outside.deletion_answer = Some(StatusCode::INTERNAL_SERVER_ERROR));
    cloud.let_idle("model-1").await;
    cloud.deletions(1).await;
    assert_eq!(cloud.report(&machine, "too late").await, 404);
    let fleet = cloud.fleet().await.to_string();
    assert!(!fleet.contains("too late"), "{fleet}");
}

#[tokio::test]
async fn only_the_worker_of_a_new_machine_can_report_a_failed_start() {
    let log = Log::of_this_test();
    let cloud = Cloud::start().await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    let token = &machine.join_token;
    let report =
        |token: &str, reason: &str| json!({ "joinToken": token, "reason": reason }).to_string();
    for cluster_token in [None, Some(""), Some("another-token")] {
        let status = cloud.send_report(cluster_token, report(token, "odd")).await;
        assert_eq!(status, 401, "{cluster_token:?}");
    }
    let known = Some("cluster-token");
    for unknown in ["", "another-token", &token[1..]] {
        let status = cloud.send_report(known, report(unknown, "odd")).await;
        assert_eq!(status, 404, "{unknown}");
    }
    let too_long = report(token, &format!("odd{}", "x".repeat(17 * 1024)));
    assert_eq!(cloud.send_report(known, too_long).await, 413);
    let without_reason = json!({ "joinToken": token, "note": "odd" }).to_string();
    assert_eq!(cloud.send_report(known, without_reason).await, 422);
    assert_eq!(cloud.shown("starting").await["startError"], Value::Null);
    assert!(!log.text().contains("odd"), "{}", log.text());

    // Just short enough
    let long = report(token, &"long words ".repeat(1400));
    assert!((15 * 1024..16 * 1024).contains(&long.len()));
    assert_eq!(cloud.send_report(known, long).await, 200);
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
}

#[tokio::test]
async fn a_report_becomes_one_short_line_without_secrets() {
    let log = Log::of_this_test();
    let cloud = Cloud::start().await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    let prefix = "The worker has reported: ";

    let many_lines = "a line\r\n\u{1b}[31mred\u{7}\u{9b}2J\u{2028}".repeat(250);
    assert!(many_lines.chars().count() > 5000);
    assert_eq!(cloud.report(&machine, &many_lines).await, 200);
    let shown = cloud.shown("starting").await;
    let error = shown["startError"].as_str().unwrap();
    let error = error.strip_prefix(prefix).unwrap();
    assert!(error.starts_with("a line [31mred 2J a line"), "{error}");
    assert!((400..=500).contains(&error.chars().count()), "{error}");
    assert!(!error.contains(char::is_control), "{error}");

    let token = &machine.join_token;
    let short = "no such key: ";
    let up_to_the_end = "x y ".repeat(122);
    let note = "the message is left out because it repeats a secret";
    for reason in [
        format!("{short}{token}"),
        format!("{short}cluster-token"),
        // The gateway would cut it in the middle
        format!("{up_to_the_end}{token}"),
        // The worker has cut it
        format!("{short}{}", &token[..12]),
    ] {
        assert_eq!(cloud.report(&machine, "another reason").await, 200);
        assert_eq!(cloud.report(&machine, &reason).await, 200);
        let error = &cloud.shown("starting").await["startError"];
        assert_eq!(*error, format!("{prefix}{note}"), "{reason}");
    }
    cloud.say(|| pod("TERMINATED", 0, None));
    let (_, body) = finished(reply).await;
    let fleet = cloud.fleet().await.to_string();
    assert!(fleet.contains(note), "{fleet}");
    for text in [body, fleet, log.text()] {
        assert!(!text.contains(&token[..12]), "{text}");
        assert!(!text.contains("cluster-token"), "{text}");
    }
}

#[tokio::test]
async fn what_a_provider_says_about_a_machine_is_searched_for_secrets() {
    let log = Log::of_this_test();
    let outside = Outside {
        refusals: [("cloud: gpu", 400)].into(),
        fallback: Some(ProviderKind::Openstack),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let reply = cloud.gateway.ask(false);
    let token = cloud.machine(2).await.join_token;
    let said = format!("No host takes {token}.");
    let server = json!({ "status": "ERROR", "fault": { "message": said } });
    cloud.say(move || Json(json!({ "server": server.clone() })));
    let (_, body) = finished(reply).await;
    let fleet = cloud.fleet().await.to_string();
    for (place, text) in [("fleet", &fleet), ("log", &log.text())] {
        let note = "The provider says: the message is left out because it repeats a secret";
        assert!(text.contains(note), "{place}: {text}");
    }
    for text in [body, fleet, log.text()] {
        assert!(!text.contains(&token), "{text}");
    }
}

#[tokio::test]
async fn a_silent_provider_holds_up_only_the_machine_it_is_asked_about() {
    let cloud = Cloud::start().await;
    cloud.set(|outside| outside.silent_about = Some("pod-1".to_string()));
    let (first, _worker) = cloud.warm_worker("model-1").await;
    let (second, _worker) = cloud.warm_worker("model-2").await;

    cloud.let_idle("model-1").await;
    cloud.deletions(1).await;
    cloud.let_idle("model-2").await;
    cloud.lease_gone(&second).await;
    let deletions = cloud.deletions(2).await;
    assert_eq!(deletions, [recorded("pod-1"), recorded("pod-2")]);
    let worker_id = first.worker_id.as_ref().unwrap();
    cloud.set(|outside| assert!(outside.leases.contains_key(worker_id)));
}

#[tokio::test]
async fn a_new_machine_that_the_provider_does_not_know_yet_is_not_gone() {
    let cloud = Cloud::start().await;
    cloud.set(|outside| outside.deletion_answer = Some(StatusCode::NOT_FOUND));
    let (machine, _worker) = cloud.warm_worker("model-1").await;
    cloud.let_idle("model-1").await;
    let deletions = cloud.deletions(3).await;
    assert!(deletions.iter().all(|call| *call == recorded("pod-1")));

    cloud.set(|outside| outside.deletion_answer = None);
    cloud.lease_gone(&machine).await;
}

#[tokio::test]
async fn an_older_machine_that_the_provider_does_not_know_is_gone() {
    let timing = MachineTiming {
        settling: Duration::from_millis(500),
        ..quick()
    };
    let outside = Outside {
        deletion_answer: Some(StatusCode::NOT_FOUND),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, timing).await;
    let (machine, _worker) = cloud.warm_worker("model-1").await;
    sleep(timing.settling).await;
    cloud.let_idle("model-1").await;
    cloud.lease_gone(&machine).await;
    assert_eq!(cloud.deletions(1).await, [recorded("pod-1")]);
}

#[tokio::test]
async fn an_idle_machine_without_an_id_is_deleted_as_soon_as_it_has_one() {
    let cloud = Cloud::start().await;
    cloud.set(|outside| outside.provider_is_slow = true);
    let (machine, mut worker) = cloud.warm_worker("model-1").await;
    cloud.let_idle("model-1").await;
    assert_eq!(worker.closed().await, Some(REFUSED));

    cloud.set(|outside| outside.provider_is_slow = false);
    assert_eq!(cloud.deletions(1).await[0].0, "pod-1");
    cloud.lease_gone(&machine).await;
}

#[tokio::test]
async fn a_machine_is_deleted_at_once_if_the_gateway_waits_for_no_lost_workers() {
    let timing = MachineTiming {
        reconnect: Duration::ZERO,
        ..quick()
    };
    let cloud = Cloud::start_with(Outside::default(), timing).await;
    let (machine, worker) = cloud.warm_worker("model-1").await;
    cloud.lease(&machine, &tunnel_to(&machine)).await;
    drop(worker);
    cloud.lease_gone(&machine).await;
    assert_eq!(cloud.deletions(1).await, [recorded("pod-1")]);
    assert!(!cloud.gateway.is_warm().await);
}

#[tokio::test]
async fn a_leftover_machine_is_deleted_until_the_provider_confirms_it() {
    // Its worker had not joined when the Gateway stopped, and the request it was for has failed since
    let outside = Outside {
        deletion_answer: Some(StatusCode::INTERNAL_SERVER_ERROR),
        ..with_leases([leftover("wrk-1", "")])
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    assert_eq!(cloud.deletions(2).await[1], recorded("pod-of-wrk-1"));

    cloud.set(|outside| outside.deletion_answer = None);
    cloud.no_leases().await;
}

#[tokio::test]
async fn no_machine_is_rented_before_the_earlier_ones_are_known() {
    let outside = Outside {
        leases_unreadable: true,
        ..with_leases([leftover("wrk-1", &survivor().await)])
    };
    // The Gateway would not ask for the leases again before the end of this test
    let timing = MachineTiming {
        lease_pause: Duration::from_secs(3600),
        ..quick()
    };
    let cloud = Cloud::start_with(outside, timing).await;
    let (status, body) = finished(cloud.gateway.ask(false)).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("machines of an earlier run"), "{body}");
    assert!(!body.contains("http://"), "{body}");
    // The operator learns more: what has gone wrong with which address
    let attempt = cloud.failed(1).await.remove(0);
    let reason = attempt["reason"].as_str().unwrap();
    assert!(reason.contains("machines of an earlier run"), "{reason}");
    assert!(reason.contains("http://"), "{reason}");
    assert_eq!(attempt.get("instanceType"), None);
    assert_eq!(cloud.stranger().await.closed().await, Some(NOT_YET));

    // But the next request does, and gets the worker that has been running all the time
    cloud.set(|outside| outside.leases_unreadable = false);
    let (status, body) = finished(cloud.gateway.ask(false)).await;
    assert_eq!(status, 200, "{body}");
    cloud.set(|outside| assert!(outside.machines.is_empty()));
    assert_eq!(cloud.stranger().await.closed().await, Some(REFUSED));
}

#[tokio::test]
async fn a_request_does_not_rent_a_machine_next_to_one_that_is_found_in_the_meantime() {
    let (deployment, wait) = oneshot::channel();
    let outside = Outside {
        // A second one would be allowed, but a single request doesn't need it
        replicas: 2,
        leases_unreadable: true,
        deployment_waits_for: Some(wait),
        ..with_leases([leftover("wrk-1", &survivor().await)])
    };
    // The Gateway would not ask for the leases again before the end of this test
    let timing = MachineTiming {
        lease_pause: Duration::from_secs(3600),
        ..quick()
    };
    let cloud = Cloud::start_with(outside, timing).await;
    cloud.listed(1).await;
    let reply = cloud.gateway.ask(false);
    cloud.set(|outside| outside.leases_unreadable = false);
    cloud.read_leases_during_a_start(deployment).await;
    let (status, body) = finished(reply).await;
    assert_eq!(status, 200, "{body}");
    cloud.set(|outside| assert!(outside.machines.is_empty()));
}

#[tokio::test]
async fn a_machine_that_is_found_counts_as_a_replica_before_another_one_is_rented() {
    let outside = Outside {
        replicas: 2,
        credentials_unreadable: true,
        ..with_leases([leftover("wrk-1", &survivor().await)])
    };
    let timing = MachineTiming {
        second_look: Duration::from_secs(3600),
        ..quick()
    };
    let cloud = Cloud::start_with(outside, timing).await;
    let (_machine, _worker) = cloud.warm_worker("model-1").await;
    let record = cloud.warm("model-1").await;
    record.in_flight.store(4, Ordering::SeqCst);
    let (deployment, wait) = oneshot::channel();
    cloud.set(|outside| {
        outside.credentials_unreadable = false;
        outside.deployment_waits_for = Some(wait);
    });
    cloud.warm("model-1").await;
    cloud.read_leases_during_a_start(deployment).await;
    sleep(Duration::from_millis(200)).await;
    cloud.set(|outside| assert_eq!(outside.machines.len(), 1));
}

#[tokio::test]
async fn a_sold_out_instance_type_leads_to_the_next_one() {
    let outside = Outside {
        instance_types: vec!["gpu-a", "gpu-b"],
        refusals: [("cloud: gpu-a", 400)].into(),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let reply = cloud.gateway.ask(false);
    let refused = cloud.machine(1).await;
    let machine = cloud.machine(2).await;
    assert_ne!(refused.worker_id, machine.worker_id);
    assert_ne!(refused.join_token, machine.join_token);
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    assert_eq!(cloud.orders(), ["cloud: gpu-a", "cloud: gpu-b"]);

    // Perhaps the first one is free again
    cloud.set(|outside| outside.refusals.clear());
    cloud.let_idle("model-1").await;
    cloud.lease_gone(&machine).await;
    let _reply = cloud.gateway.ask(false);
    cloud.machine(3).await;
    assert_eq!(cloud.orders()[2], "cloud: gpu-a");
}

#[tokio::test]
async fn a_client_learns_with_which_status_a_provider_has_refused_each_instance_type() {
    let log = Log::of_this_test();
    let outside = Outside {
        instance_types: vec!["gpu-a", "gpu-b", "gpu-a"],
        refusals: [("cloud: gpu-a", 400), ("cloud: gpu-b", 409)].into(),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let (status, body) = finished(cloud.gateway.ask(false)).await;
    assert_eq!(status, 503, "{body}");
    // The first type is in the list twice, but one order is enough
    assert_eq!(cloud.orders(), ["cloud: gpu-a", "cloud: gpu-b"]);
    let log = log.text();
    for (name, status) in [("gpu-a", "400 Bad Request"), ("gpu-b", "409 Conflict")] {
        let answer = format!("'{name}': {status}");
        assert_eq!(body.matches(&answer).count(), 1, "{body}");
        let explained = |line: &str| {
            line.contains(&format!("instance_type={name}"))
                && line.contains(&format!("{status}: no capacity for account-1"))
        };
        assert!(log.lines().any(explained), "{log}");
    }
    // The provider's own words and its address are only for the operator
    assert!(!body.contains("account-1"), "{body}");
    assert!(!body.contains("http://"), "{body}");
}

#[tokio::test]
async fn only_a_refused_type_leads_to_another_one_at_the_same_provider() {
    // The credit is used up, or nobody knows whether there is a machine. Then the driver has asked
    // again twice.
    for (status, calls) in [(402, 1), (502, 3)] {
        let outside = Outside {
            instance_types: vec!["gpu-a", "gpu-b"],
            fallback: Some(ProviderKind::Runpod),
            refusals: [("cloud: gpu-a", status)].into(),
            ..Outside::default()
        };
        let cloud = Cloud::start_with(outside, quick()).await;
        let reply = cloud.gateway.ask(false);
        let machine = cloud.machine(calls + 1).await;
        let mut worker = cloud.join(&machine).await;
        worker.answer_request().await;
        assert_eq!(finished(reply).await.0, 200, "{status}");
        let mut expected = vec!["cloud: gpu-a"; calls];
        expected.push("other: gpu-a");
        assert_eq!(cloud.orders(), expected, "{status}");
    }
}

#[tokio::test]
async fn one_list_can_name_the_types_of_two_clouds() {
    let outside = Outside {
        instance_types: vec!["NVIDIA RTX A5000", "g6.xlarge"],
        fallback: Some(ProviderKind::AwsEc2),
        // The first one is sold out, and the other two belong to the other cloud
        refusals: [
            ("cloud: NVIDIA RTX A5000", 400),
            ("cloud: g6.xlarge", 400),
            ("other: NVIDIA RTX A5000", 400),
        ]
        .into(),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(4).await;
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    let expected = [
        "cloud: NVIDIA RTX A5000",
        "cloud: g6.xlarge",
        "other: NVIDIA RTX A5000",
        "other: g6.xlarge",
    ];
    assert_eq!(cloud.orders(), expected);
}

#[tokio::test]
async fn no_further_type_is_ordered_once_another_worker_has_joined() {
    let outside = Outside {
        instance_types: vec!["gpu-a", "gpu-b"],
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    // Whoever names the provider gets a machine of their own
    let coordinator = Arc::clone(&cloud.gateway.coordinator);
    let named = tokio::spawn(async move {
        let worker = coordinator.acquire_worker_for_target("model-1", Some("cloud"), 0);
        worker.await.map(drop)
    });
    let machine = cloud.machine(1).await;
    cloud.lease(&machine, "").await;
    cloud.set(|outside| {
        outside.provider_is_slow = true;
        outside.refusals = [("cloud: gpu-a", 400)].into();
    });
    let reply = cloud.gateway.ask(false);
    cloud.machine(2).await;

    // The first machine can answer both requests, and only then the second order is refused
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    named.await.unwrap().unwrap();
    cloud.set(|outside| outside.provider_is_slow = false);
    let expected = refused("gpu-a", "400 Bad Request");
    assert_eq!(cloud.failed(1).await, [expected]);
    assert_eq!(cloud.orders(), ["cloud: gpu-a", "cloud: gpu-a"]);
}

#[tokio::test]
async fn the_fleet_shows_the_failed_attempts_of_the_last_start() {
    let outside = Outside {
        instance_types: vec!["gpu-a", "gpu-b"],
        refusals: [("cloud: gpu-a", 400), ("cloud: gpu-b", 409)].into(),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let (status, body) = finished(cloud.gateway.ask(false)).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("`ngpu fleet`"), "{body}");
    // Whoever looks there at once finds everything already
    let sold_out = refused("gpu-a", "400 Bad Request");
    let expected = [sold_out.clone(), refused("gpu-b", "409 Conflict")];
    assert_eq!(failed_attempts(&cloud.fleet().await), expected);
    sleep(Duration::from_millis(100)).await;
    let age = &cloud.fleet().await["failedAttempts"][0]["agoMs"];
    assert!(age.as_u64().unwrap() >= 100, "{age}");

    // The next start gets the second type
    cloud.set(|outside| outside.refusals = [("cloud: gpu-a", 400)].into());
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(4).await;
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    assert_eq!(cloud.failed(1).await, [sold_out]);
    assert_eq!(cloud.shown("ready").await["instanceType"], "gpu-b");

    // And the one after it gets the first
    cloud.set(|outside| outside.refusals.clear());
    cloud.let_idle("model-1").await;
    cloud.lease_gone(&machine).await;
    let _reply = cloud.gateway.ask(false);
    cloud.failed(0).await;
    assert_eq!(cloud.shown("starting").await["instanceType"], "gpu-a");
}

#[tokio::test]
async fn the_fleet_shows_that_no_mac_was_free() {
    let outside = Outside {
        fallback: Some(ProviderKind::RemoteNode),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let _reply = cloud.gateway.ask(false);
    cloud.machine(1).await;
    let expected = json!({
        "modelId": "model-1",
        "providerId": "other",
        "providerKind": "remote-node",
        "reason": "no connected idle standby node with >= 1024 MiB VRAM",
    });
    assert_eq!(cloud.failed(1).await, [expected]);
}

#[tokio::test]
async fn a_request_that_needs_no_start_keeps_the_failed_attempts() {
    let outside = Outside {
        instance_types: vec!["gpu-a", "gpu-b"],
        refusals: [("cloud: gpu-a", 400)].into(),
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let coordinator = Arc::clone(&cloud.gateway.coordinator);
    let named = tokio::spawn(async move {
        let worker = coordinator.acquire_worker_for_target("model-1", Some("cloud"), 0);
        worker.await.map(drop)
    });
    let machine = cloud.machine(2).await;
    let mut worker = cloud.join(&machine).await;
    named.await.unwrap().unwrap();
    let expected = [refused("gpu-a", "400 Bad Request")];
    assert_eq!(cloud.failed(1).await, expected);

    // Only now the Gateway learns that this is the worker of the deployment's own provider
    let reply = cloud.gateway.ask(false);
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    assert_eq!(failed_attempts(&cloud.fleet().await), expected);
    assert_eq!(cloud.orders().len(), 2);
}

#[tokio::test]
async fn a_client_does_not_learn_what_a_provider_says_about_the_account() {
    let log = Log::of_this_test();
    let answer = "<Response><Errors><Error><Code>UnauthorizedOperation</Code><Message>User: \
        arn:aws:iam::123456789012:user/gateway is not authorized to perform: ec2:RunInstances\
        </Message></Error></Errors><RequestID>request-1</RequestID></Response>";
    let ec2 = serve(Router::new().fallback(async move || (StatusCode::FORBIDDEN, answer))).await;
    let record = provider_at(ec2, "cloud", ProviderKind::AwsEc2);
    let outside = Arc::default();
    let control_plane = control_plane_with(deployment_on(record.clone()));
    let control_plane = control_plane.merge(lease_routes(&outside, record));
    let gateway = TestGateway::with_control_plane(control_plane, quick()).await;
    let (status, body) = finished(gateway.ask(false)).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("UnauthorizedOperation"), "{body}");
    assert!(!body.contains("123456789012"), "{body}");
    let log = log.text();
    assert!(
        log.contains("UnauthorizedOperation: User: arn:aws:iam::123456789012"),
        "{log}"
    );
}

#[tokio::test]
async fn the_gateway_asks_for_the_leases_until_it_gets_them() {
    let outside = Outside {
        leases_unreadable: true,
        ..with_leases([leftover("wrk-1", "")])
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    cloud.listed(3).await;
    cloud.set(|outside| outside.leases_unreadable = false);
    cloud.no_leases().await;
    assert_eq!(cloud.deletions(1).await, [recorded("pod-of-wrk-1")]);
}

#[tokio::test]
async fn a_lease_stays_as_long_as_its_provider_cannot_be_resolved() {
    let outside = Outside {
        credentials_unreadable: true,
        ..with_leases([leftover("wrk-1", "")])
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    cloud.listed(3).await;
    cloud.set(|outside| {
        assert_eq!(outside.leases.len(), 1);
        assert!(outside.deletions.is_empty());
        outside.credentials_unreadable = false;
    });
    cloud.no_leases().await;
    assert_eq!(cloud.deletions(1).await, [recorded("pod-of-wrk-1")]);
}

#[tokio::test]
async fn a_lease_that_makes_no_sense_holds_up_only_itself() {
    let mut strange = leftover("wrk-1", "");
    strange["engine"] = json!("an engine that only a newer Gateway knows");
    let cloud = Cloud::start_with(with_leases([strange, leftover("wrk-2", "")]), quick()).await;
    assert_eq!(cloud.deletions(1).await, [recorded("pod-of-wrk-2")]);
    cloud.listed(3).await;
    cloud.set(|outside| assert!(outside.leases.contains_key("wrk-1")));
}

#[tokio::test]
async fn the_machine_of_a_deleted_deployment_is_deleted() {
    let mut lease = leftover("wrk-1", "");
    lease["deploymentId"] = Value::Null;
    let cloud = Cloud::start_with(with_leases([lease]), quick()).await;
    cloud.no_leases().await;
    assert_eq!(cloud.deletions(1).await, [recorded("pod-of-wrk-1")]);
}

#[tokio::test]
async fn the_fleet_shows_a_machine_from_its_creation_until_it_is_gone() {
    let cloud = Cloud::start().await;
    cloud.set(|outside| {
        outside.provider_is_slow = true;
        outside.deletion_answer = Some(StatusCode::INTERNAL_SERVER_ERROR);
    });
    let _reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    let mut expected = json!({
        "workerId": machine.worker_id,
        "modelId": "model-1",
        "providerId": "cloud",
        "providerKind": "runpod",
        "instanceType": "gpu",
        "state": "starting",
    });
    assert_eq!(cloud.shown("starting").await, expected);

    cloud.set(|outside| outside.provider_is_slow = false);
    cloud.lease(&machine, "").await;
    expected["providerInstanceId"] = json!("pod-1");
    assert_eq!(cloud.shown("starting").await, expected);

    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    expected["state"] = json!("ready");
    assert_eq!(cloud.shown("ready").await, expected);

    cloud.let_idle("model-1").await;
    expected["state"] = json!("deleting");
    cloud.deletions(2).await;
    let mut shown = cloud.shown("deleting").await;
    let error = shown["deletionError"].take();
    assert!(error.as_str().unwrap().contains("500"), "{error}");
    shown.as_object_mut().unwrap().remove("deletionError");
    assert_eq!(shown, expected);

    cloud.set(|outside| outside.deletion_answer = None);
    cloud.lease_gone(&machine).await;
    assert_eq!(cloud.fleet().await["cloudMachines"], json!([]));
}

#[tokio::test]
async fn the_fleet_shows_a_machine_that_the_gateway_cannot_delete() {
    let outside = Outside {
        credentials_unreadable: true,
        ..with_leases([leftover("wrk-1", "")])
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let shown = cloud.shown("deleting").await;
    assert_eq!(shown["providerId"], "cloud");
    assert_eq!(shown["providerInstanceId"], "pod-of-wrk-1");
    let error = shown["deletionError"].as_str().unwrap();
    assert!(error.contains("no readable record"), "{error}");

    cloud.set(|outside| outside.credentials_unreadable = false);
    cloud.no_leases().await;
    assert_eq!(cloud.fleet().await["cloudMachines"], json!([]));
}

#[tokio::test]
async fn requests_wait_for_a_worker_that_has_lost_its_connection() {
    let cloud = Cloud::start().await;
    let (machine, worker) = cloud.warm_worker("model-1").await;
    drop(worker);
    let shown = cloud.shown("reconnecting").await;
    assert_eq!(shown["providerInstanceId"], "pod-1");
    assert_eq!(cloud.fleet().await["workers"], json!([]));

    let (streamed, whole) = (cloud.gateway.ask(true), cloud.gateway.ask(false));
    sleep(Duration::from_millis(200)).await;
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    worker.answer_request().await;
    assert_eq!(finished(whole).await.0, 200);
    let (_, body) = finished(streamed).await;
    assert!(body.starts_with(": keepalive"), "{body}");
    assert!(body.ends_with("{}"), "{body}");
    cloud.shown("ready").await;
    cloud.set(|outside| {
        assert_eq!(outside.machines.len(), 1);
        assert!(outside.deletions.is_empty());
    });
}

#[tokio::test]
async fn a_new_machine_takes_over_from_a_worker_that_does_not_return() {
    let timing = MachineTiming {
        reconnect: Duration::from_millis(500),
        ..quick()
    };
    let cloud = Cloud::start_with(Outside::default(), timing).await;
    let (machine, worker) = cloud.warm_worker("model-1").await;
    let lost = Instant::now();
    drop(worker);
    cloud.shown("reconnecting").await;
    let reply = cloud.gateway.ask(false);

    let second = cloud.machine(2).await;
    assert!(lost.elapsed() >= timing.reconnect);
    let mut other = cloud.join(&second).await;
    other.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    cloud.lease_gone(&machine).await;
    assert_eq!(cloud.deletions(1).await, [recorded("pod-1")]);

    // Too late
    let mut worker = cloud.join(&machine).await;
    assert_eq!(worker.closed().await, Some(REFUSED));
}

#[tokio::test]
async fn an_older_error_does_not_fail_a_request_that_has_waited_for_a_lost_worker() {
    let timing = MachineTiming {
        reconnect: Duration::from_millis(500),
        ..quick()
    };
    let outside = Outside {
        replicas: 2,
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, timing).await;
    let (_machine, worker) = cloud.warm_worker("model-1").await;
    // The Gateway wants a second machine because the first one has all the requests that it can take
    cloud.set(|outside| outside.refusals = [("cloud: gpu", 400)].into());
    let record = cloud.warm("model-1").await;
    record.in_flight.store(4, Ordering::SeqCst);
    cloud.warm("model-1").await;
    record.in_flight.store(0, Ordering::SeqCst);
    cloud.machine(2).await;
    cloud.shown("ready").await;
    cloud.set(|outside| outside.refusals.clear());

    drop(worker);
    cloud.shown("reconnecting").await;
    let reply = cloud.gateway.ask(false);
    let third = cloud.machine(3).await;
    let mut other = cloud.join(&third).await;
    other.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
}

#[tokio::test]
async fn another_replica_answers_while_a_worker_is_away() {
    let outside = Outside {
        replicas: 2,
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let (_machine, worker) = cloud.warm_worker("model-1").await;
    let record = cloud.warm("model-1").await;
    record.in_flight.store(4, Ordering::SeqCst);
    cloud.warm("model-1").await;
    let second = cloud.machine(2).await;
    let mut other = cloud.join(&second).await;
    cloud.all_shown(&["ready", "ready"]).await;
    record.in_flight.store(0, Ordering::SeqCst);

    drop(worker);
    cloud.all_shown(&["reconnecting", "ready"]).await;
    let coordinator = &cloud.gateway.coordinator;
    // More than one worker can take, but the one that is away counts as a replica
    let mut leases = Vec::new();
    for prefix in 0..5 {
        let lease = coordinator.acquire_worker("model-1", prefix).await.unwrap();
        assert_eq!(Some(&lease.worker.worker_id), second.worker_id.as_ref());
        leases.push(lease);
    }
    let reply = cloud.gateway.ask(false);
    other.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    sleep(Duration::from_millis(200)).await;
    cloud.set(|outside| assert_eq!(outside.machines.len(), 2));
}

#[tokio::test]
async fn an_idle_machine_does_not_wait_for_its_worker() {
    let cloud = Cloud::start().await;
    let (machine, worker) = cloud.warm_worker("model-1").await;
    let record = cloud.warm("model-1").await;
    drop(worker);
    cloud.shown("reconnecting").await;
    record.last_active_ms.store(0, Ordering::SeqCst);
    cloud.lease_gone(&machine).await;
    assert_eq!(cloud.deletions(1).await, [recorded("pod-1")]);
}

#[tokio::test]
async fn a_worker_that_a_request_waits_for_is_not_idle() {
    let cloud = Cloud::start().await;
    let (machine, worker) = cloud.warm_worker("model-1").await;
    let record = cloud.warm("model-1").await;
    drop(worker);
    cloud.shown("reconnecting").await;
    let reply = cloud.gateway.ask(false);
    let deadline = Instant::now() + PATIENCE;
    while record.in_flight.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "the request doesn't wait");
        sleep(Duration::from_millis(10)).await;
    }

    // The Gateway looks for idle workers every second
    record.last_active_ms.store(0, Ordering::SeqCst);
    sleep(Duration::from_millis(1500)).await;
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    assert_eq!(record.in_flight.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_worker_gets_the_whole_time_to_return_whenever_it_is_lost() {
    let timing = MachineTiming {
        reconnect: Duration::from_secs(2),
        ..quick()
    };
    let cloud = Cloud::start_with(Outside::default(), timing).await;
    let (machine, worker) = cloud.warm_worker("model-1").await;
    drop(worker);
    cloud.shown("reconnecting").await;
    sleep(Duration::from_secs(1)).await;
    let worker = cloud.join(&machine).await;
    cloud.shown("ready").await;

    let lost = Instant::now();
    drop(worker);
    cloud.deletions(1).await;
    assert!(lost.elapsed() >= timing.reconnect, "{:?}", lost.elapsed());
}

#[tokio::test]
async fn a_worker_that_has_come_back_in_time_stays() {
    let timing = MachineTiming {
        reconnect: Duration::from_secs(2),
        ..quick()
    };
    let cloud = Cloud::start_with(Outside::default(), timing).await;
    let (machine, worker) = cloud.warm_worker("model-1").await;
    drop(worker);
    cloud.shown("reconnecting").await;
    let mut worker = cloud.join(&machine).await;

    sleep(timing.reconnect + Duration::from_millis(500)).await;
    let reply = cloud.gateway.ask(false);
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    cloud.shown("ready").await;
}

#[tokio::test]
async fn a_new_connection_of_a_worker_replaces_the_old_one() {
    let cloud = Cloud::start().await;
    let (machine, mut old) = cloud.warm_worker("model-1").await;
    let interrupted = cloud.gateway.ask(false);
    old.expect_request().await;

    // The worker has noticed before the Gateway that its connection is broken
    let mut new = cloud.join(&machine).await;
    assert_eq!(old.closed().await, Some(REFUSED));
    let (status, body) = finished(interrupted).await;
    assert_eq!(status, 502, "{body}");

    let reply = cloud.gateway.ask(false);
    new.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    cloud.shown("ready").await;
}

#[tokio::test]
async fn a_used_token_registers_no_other_worker() {
    let cloud = Cloud::start().await;
    let (machine, worker) = cloud.warm_worker("model-1").await;
    assert_eq!(
        cloud.register(&machine, NOWHERE).await,
        StatusCode::UNAUTHORIZED
    );
    drop(worker);
    cloud.shown("reconnecting").await;
    assert_eq!(
        cloud.register(&machine, NOWHERE).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(!cloud.gateway.is_warm().await);
}

#[tokio::test]
async fn a_worker_that_registered_over_http_does_not_return_through_a_tunnel() {
    let cloud = Cloud::start().await;
    let _reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    assert_eq!(cloud.register(&machine, NOWHERE).await, StatusCode::OK);
    let mut worker = cloud.join(&machine).await;
    assert_eq!(worker.closed().await, Some(REFUSED));
    cloud.shown("ready").await;
}

#[tokio::test]
async fn a_frozen_worker_fails_its_requests_and_gets_no_more() {
    let timing = MachineTiming {
        silence: Duration::from_secs(1),
        ..quick()
    };
    let cloud = Cloud::start_with(Outside::default(), timing).await;
    let (machine, mut frozen) = cloud.warm_worker("model-1").await;
    let reply = cloud.gateway.ask(false);
    frozen.expect_request().await;
    let (status, body) = finished(reply).await;
    assert_eq!(status, 502, "{body}");
    assert!(body.contains("sent nothing for 1s"), "{body}");
    cloud.shown("reconnecting").await;

    let reply = cloud.gateway.ask(false);
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
}

#[tokio::test]
async fn a_worker_that_has_stopped_reading_counts_as_frozen_too() {
    let timing = MachineTiming {
        silence: Duration::from_secs(1),
        ..quick()
    };
    let cloud = Cloud::start_with(Outside::default(), timing).await;
    let (machine, _frozen) = cloud.warm_worker("model-1").await;
    // More than fits into the buffers of the connection, so that the Gateway cannot send all of it
    let request = cloud.gateway.coordinator.tunnels.proxy_http(
        machine.worker_id.as_ref().unwrap(),
        "/v1/chat/completions",
        Vec::new(),
        Bytes::from(vec![0; 16 << 20]),
    );
    let answer = tokio::time::timeout(PATIENCE, request).await;
    assert!(answer.expect("the request is still open").is_err());
    cloud.shown("reconnecting").await;
}

#[tokio::test]
async fn a_worker_hears_at_once_that_it_was_taken_in() {
    let cloud = Cloud::start().await;
    let (_machine, mut worker) = cloud.warm_worker("model-1").await;
    worker.expect_ping().await;
}

#[tokio::test]
async fn a_worker_without_requests_stays_connected() {
    let timing = MachineTiming {
        silence: Duration::from_secs(1),
        ..quick()
    };
    let cloud = Cloud::start_with(Outside::default(), timing).await;
    let (_machine, mut worker) = cloud.warm_worker("model-1").await;
    for _ in 0..8 {
        worker.ping().await;
        sleep(Duration::from_millis(200)).await;
    }
    let reply = cloud.gateway.ask(false);
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
}

#[tokio::test]
async fn a_machine_is_deleted_at_once_when_its_worker_reports_its_end() {
    let cloud = Cloud::start().await;
    let (machine, mut worker) = cloud.warm_worker("model-1").await;
    let whole = cloud.gateway.ask(false);
    worker.expect_request().await;
    let streamed = cloud.gateway.ask(true);
    let stream_id = worker.expect_request().await;
    worker
        .begin_reply(&stream_id, 200, "text/event-stream", "data: {}\n\n")
        .await;
    worker
        .send(NodeToGatewayFrame::EngineExited {
            worker_id: machine.worker_id.clone().unwrap(),
            message: KILLED.to_string(),
        })
        .await;
    let (status, body) = finished(whole).await;
    assert_eq!(status, 502);
    assert!(body.contains(KILLED), "{body}");
    let (_, body) = finished(streamed).await;
    assert!(body.contains(KILLED), "{body}");
    assert_eq!(worker.closed().await, Some(REFUSED));
    cloud.lease_gone(&machine).await;
    assert_eq!(cloud.deletions(1).await, [recorded("pod-1")]);

    let reply = cloud.gateway.ask(false);
    let second = cloud.machine(2).await;
    let mut other = cloud.join(&second).await;
    other.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
}

#[tokio::test]
async fn a_worker_returns_after_a_restart_of_the_gateway() {
    let before = Cloud::start().await;
    let (machine, _worker) = before.warm_worker("model-1").await;
    let lease = before.lease(&machine, &tunnel_to(&machine)).await;

    // Another Gateway that knows only what the first one has written
    let after = Cloud::start_with(with_leases([lease.clone()]), quick()).await;
    let shown = after.shown("reconnecting").await;
    assert_eq!(shown.get("instanceType"), None);
    let reply = after.gateway.ask(false);
    let mut worker = after.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
    assert_eq!(after.lease(&machine, &tunnel_to(&machine)).await, lease);
    after.set(|outside| {
        assert!(outside.machines.is_empty());
        assert!(outside.deletions.is_empty());
    });
}

#[tokio::test]
async fn a_worker_that_does_not_return_after_a_restart_loses_its_machine() {
    let before = Cloud::start().await;
    let (machine, _worker) = before.warm_worker("model-1").await;
    let lease = before.lease(&machine, &tunnel_to(&machine)).await;

    let timing = MachineTiming {
        reconnect: Duration::from_millis(500),
        ..quick()
    };
    let after = Cloud::start_with(with_leases([lease]), timing).await;
    after.shown("reconnecting").await;
    after.no_leases().await;
    assert_eq!(after.deletions(1).await, [recorded("pod-1")]);
}

#[tokio::test]
async fn a_restarted_gateway_goes_on_deleting_what_was_given_up_before() {
    let outside = Outside {
        deletion_answer: Some(StatusCode::INTERNAL_SERVER_ERROR),
        ..Outside::default()
    };
    let before = Cloud::start_with(outside, quick()).await;
    let (machine, _worker) = before.warm_worker("model-1").await;
    before.lease(&machine, &tunnel_to(&machine)).await;
    before.let_idle("model-1").await;
    let lease = before.lease(&machine, "").await;

    // It would wait a minute for a worker that may still return
    let after = Cloud::start_with(with_leases([lease]), quick()).await;
    after.no_leases().await;
    assert_eq!(after.deletions(1).await, [recorded("pod-1")]);
}

#[tokio::test]
async fn a_start_goes_on_without_the_client_that_has_caused_it() {
    let cloud = Cloud::start().await;
    let ask = || {
        let coordinator = Arc::clone(&cloud.gateway.coordinator);
        tokio::spawn(async move {
            let worker = coordinator.acquire_worker_for_target("model-1", Some("cloud"), 0);
            worker.await.map(|lease| lease.worker.worker_id.clone())
        })
    };
    let first = ask();
    let machine = cloud.machine(1).await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    let second = ask();
    sleep(Duration::from_millis(200)).await;
    let _worker = cloud.join(&machine).await;
    assert_eq!(second.await.unwrap().ok(), machine.worker_id);
    assert_eq!(cloud.orders(), ["cloud: gpu"]);
}

/// The Control Plane has told once that the model can have two workers. That still holds after a moment in
/// which it has told nothing.
#[tokio::test]
async fn a_failed_lookup_does_not_lower_a_limit_that_is_known() {
    let outside = Outside {
        replicas: 2,
        ..Outside::default()
    };
    let cloud = Cloud::start_with(outside, quick()).await;
    let (_machine, _worker) = cloud.warm_worker("model-1").await;
    let coordinator = &cloud.gateway.coordinator;
    let mut busy = Vec::new();
    for _ in 0..4 {
        busy.push(coordinator.acquire_worker("model-1", 0).await.unwrap());
    }

    cloud.set(|outside| outside.deployments_unreadable = true);
    busy.push(coordinator.acquire_worker("model-1", 0).await.unwrap());
    cloud
        .find("a second lookup", |outside| outside.lookups.get(1).cloned())
        .await;
    sleep(Duration::from_millis(100)).await;
    assert_eq!(cloud.orders().len(), 1);

    cloud.set(|outside| outside.deployments_unreadable = false);
    busy.push(coordinator.acquire_worker("model-1", 0).await.unwrap());
    cloud.machine(2).await;
}
