//! Plays a cloud provider, the Control Plane and the workers on rented machines, and checks that the
//! Gateway never loses track of a machine.

use crate::{
    coordinator::MachineTiming,
    standby_engine_tests::{
        Node, PATIENCE, TestGateway, control_plane_with, deployment_on, finished, serve,
    },
};
use axum::{
    Json, Router,
    extract::Path,
    http::StatusCode,
    routing::{delete, get, post},
};
use neargpu_protocol::{
    NodeRegistrationRequest, NodeToGatewayFrame, ProviderKind, ProviderRecord,
    WorkerBootstrapPayload,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{Instant, sleep};

/// What the provider and the Control Plane have got to see, and how they are to answer.
#[derive(Default)]
struct Outside {
    /// What each machine was started with. The provider calls the first one `pod-1`.
    machines: Vec<WorkerBootstrapPayload>,
    /// The provider creates machines, but doesn't answer as long as this is set
    provider_is_slow: bool,
    /// The provider answers create calls with an error
    provider_refuses: bool,
    /// The machines that the provider was asked to delete
    deleted: Vec<String>,
    /// The leases at the Control Plane, by worker ID
    leases: BTreeMap<String, Value>,
    /// How many more leases the Control Plane refuses
    refuse_leases: usize,
}

struct Cloud {
    gateway: TestGateway,
    outside: Arc<Mutex<Outside>>,
}

impl Cloud {
    async fn start() -> Self {
        let outside = Arc::new(Mutex::new(Outside::default()));
        let address = serve(provider(&outside)).await;
        let record = ProviderRecord {
            id: "cloud".to_string(),
            name: "Cloud".to_string(),
            kind: ProviderKind::Runpod,
            endpoint_url: Some(format!("http://{address}")),
            region: "global".to_string(),
            credentials: None,
            s3_endpoint_url: None,
        };
        let control_plane =
            control_plane_with(deployment_on(record.clone())).merge(lease_routes(&outside, record));
        let timing = MachineTiming {
            lease_pause: Duration::from_millis(50),
            ..MachineTiming::from_env()
        };
        Self {
            gateway: TestGateway::with_control_plane(control_plane, timing).await,
            outside,
        }
    }

    fn set(&self, change: impl FnOnce(&mut Outside)) {
        change(&mut self.outside.lock().unwrap());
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

    /// Waits until the provider has created `pod-<number>`, and returns what it was started with.
    async fn machine(&self, number: usize) -> WorkerBootstrapPayload {
        let what = format!("pod-{number}");
        self.find(&what, |outside| outside.machines.get(number - 1).cloned())
            .await
    }

    /// Waits until the Control Plane has a lease for the machine with this address.
    async fn lease(&self, machine: &WorkerBootstrapPayload, address: &str) -> Value {
        let worker_id = machine.worker_id.as_ref().unwrap();
        let what = format!("a lease of {worker_id} with the address '{address}'");
        self.find(&what, |outside| {
            let lease = outside.leases.get(worker_id)?;
            (lease["inferenceBaseUrl"] == address).then(|| lease.clone())
        })
        .await
    }

    /// Connects the worker of a machine.
    async fn join(&self, machine: &WorkerBootstrapPayload) -> Node {
        self.join_as(NodeRegistrationRequest {
            worker_id: machine.worker_id.clone().unwrap(),
            provider_instance_id: "local-1".to_string(),
            deployment_id: machine.deployment_id.clone(),
            model_id: machine.model_id.clone(),
            inference_base_url: "tunnel://".to_string(),
            join_token: machine.join_token.clone(),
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

fn provider(outside: &Arc<Mutex<Outside>>) -> Router {
    let (created, deleted) = (Arc::clone(outside), Arc::clone(outside));
    Router::new()
        .route(
            "/pods",
            post(async move |Json(pod): Json<Value>| {
                let bootstrap = pod["env"]["WORKER_BOOTSTRAP_JSON"].as_str().unwrap();
                let id = {
                    let mut outside = created.lock().unwrap();
                    outside
                        .machines
                        .push(serde_json::from_str(bootstrap).unwrap());
                    format!("pod-{}", outside.machines.len())
                };
                while created.lock().unwrap().provider_is_slow {
                    sleep(Duration::from_millis(10)).await;
                }
                if created.lock().unwrap().provider_refuses {
                    return (StatusCode::BAD_REQUEST, Json(Value::Null));
                }
                (StatusCode::CREATED, Json(json!({ "id": id })))
            }),
        )
        .route(
            "/pods/{id}",
            delete(async move |Path(id): Path<String>| {
                deleted.lock().unwrap().deleted.push(id);
                StatusCode::NO_CONTENT
            }),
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
                let mut leases: Vec<Value> =
                    listed.lock().unwrap().leases.values().cloned().collect();
                for lease in &mut leases {
                    lease["provider"] = json!(provider);
                }
                Json(json!({ "leases": leases }))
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
    let address = format!("tunnel://{worker_id}");
    expected["inferenceBaseUrl"] = json!(address);
    assert_eq!(cloud.lease(&machine, &address).await, expected);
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
    let address = format!("tunnel://{}", machine.worker_id.as_ref().unwrap());
    let lease = cloud.lease(&machine, &address).await;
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
        outside.provider_refuses = true;
        outside.provider_is_slow = false;
    });
    let deadline = Instant::now() + PATIENCE;
    while cloud.gateway.is_warm().await {
        assert!(Instant::now() < deadline, "the worker is still in use");
        sleep(Duration::from_millis(10)).await;
    }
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
    assert!(cloud.outside.lock().unwrap().deleted.is_empty());

    cloud.join(&machine).await.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
}

#[tokio::test]
async fn the_gateway_goes_by_its_own_records_when_a_worker_joins() {
    let cloud = Cloud::start().await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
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
    let worker_id = machine.worker_id.unwrap();
    assert_eq!(listed.worker_id, worker_id);
    assert_eq!(listed.model_id, "model-1");
    assert_eq!(listed.provider_instance_id, "pod-1");
    assert_eq!(listed.inference_base_url, format!("tunnel://{worker_id}"));
}
