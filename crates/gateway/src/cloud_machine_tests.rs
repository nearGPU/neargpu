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
    future::pending,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use tokio::time::{Instant, sleep};

/// The WebSocket status code that tells a worker to end.
const REFUSED: u16 = 1008;
/// The one that tells a worker to try again later.
const NOT_YET: u16 = 1013;

/// What the provider and the Control Plane have got to see, and how they are to answer.
#[derive(Default)]
struct Outside {
    /// What each machine was started with. The provider calls the first one `pod-1`.
    machines: Vec<WorkerBootstrapPayload>,
    /// The provider creates machines, but doesn't answer as long as this is set
    provider_is_slow: bool,
    /// The provider answers create calls with an error
    provider_refuses: bool,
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

/// A call to delete a machine that still had its lease.
fn recorded(instance_id: &str) -> (String, bool) {
    (instance_id.to_string(), true)
}

struct Cloud {
    gateway: TestGateway,
    outside: Arc<Mutex<Outside>>,
}

/// The Gateway's own times, but with short pauses.
fn quick() -> MachineTiming {
    MachineTiming {
        lease_pause: Duration::from_millis(50),
        deletion_pause: Duration::from_millis(50),
        second_look: Duration::from_millis(50),
        ..MachineTiming::from_env()
    }
}

impl Cloud {
    async fn start() -> Self {
        Self::start_with(Outside::default(), quick()).await
    }

    async fn start_with(outside: Outside, timing: MachineTiming) -> Self {
        let outside = Arc::new(Mutex::new(outside));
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
    async fn listed(&self, count: usize) {
        self.find(&format!("{count} lists of leases"), |outside| {
            (outside.lists >= count).then_some(())
        })
        .await;
    }

    /// Waits until the provider was asked so many times to delete a machine, and returns every time.
    async fn deletions(&self, count: usize) -> Vec<(String, bool)> {
        self.find(&format!("{count} deletions"), |outside| {
            (outside.deletions.len() >= count).then(|| outside.deletions.clone())
        })
        .await
    }

    /// Rents a machine for a model and connects its worker.
    async fn warm_worker(&self, model_id: &'static str) -> (WorkerBootstrapPayload, Node) {
        let number = self.outside.lock().unwrap().machines.len() + 1;
        let coordinator = Arc::clone(&self.gateway.coordinator);
        let request = tokio::spawn(async move { coordinator.acquire_worker(model_id, 0).await });
        let machine = self.machine(number).await;
        let worker = self.join(&machine).await;
        request.await.unwrap().unwrap();
        (machine, worker)
    }

    /// Lets the worker of a model look as if its last request had been long ago.
    async fn let_idle(&self, model_id: &str) {
        let coordinator = &self.gateway.coordinator;
        let lease = coordinator.acquire_worker(model_id, 0).await.unwrap();
        let worker = Arc::clone(&lease.worker);
        drop(lease);
        worker.last_active_ms.store(0, Ordering::SeqCst);
    }

    /// Waits until the fleet shows a single rented machine in this state, and returns all that it says.
    async fn shown(&self, state: &str) -> Value {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let machines = self.fleet().await["cloudMachines"].take();
            if let Some([machine]) = machines.as_array().map(Vec::as_slice)
                && machine["state"] == state
            {
                return machine.clone();
            }
            assert!(Instant::now() < deadline, "not {state}: {machines}");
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
                let answer = {
                    let mut outside = deleted.lock().unwrap();
                    let mut leases = outside.leases.values();
                    let recorded = leases.any(|lease| lease["providerInstanceId"] == *id);
                    outside.deletions.push((id.clone(), recorded));
                    let silent = outside.silent_about.as_ref() == Some(&id);
                    let answer = outside.deletion_answer.unwrap_or(StatusCode::NO_CONTENT);
                    (!silent).then_some(answer)
                };
                match answer {
                    Some(status) => status,
                    None => pending().await,
                }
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
    assert!(body.contains("pod-1"), "{body}");
    assert_eq!(cloud.deletions(2).await[1], recorded("pod-1"));

    // Too late
    let mut worker = cloud.join(&machine).await;
    assert_eq!(worker.closed().await, Some(REFUSED));
    assert!(!cloud.gateway.is_warm().await);

    cloud.set(|outside| outside.deletion_answer = None);
    cloud.lease_gone(&machine).await;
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
async fn a_machine_is_deleted_when_its_worker_has_gone() {
    let cloud = Cloud::start().await;
    let (machine, worker) = cloud.warm_worker("model-1").await;
    let address = format!("tunnel://{}", machine.worker_id.as_ref().unwrap());
    cloud.lease(&machine, &address).await;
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
    let survivor = Router::new()
        .route("/health", get(async || StatusCode::OK))
        .route("/v1/chat/completions", post(async || Json(json!({}))));
    let address = format!("http://{}", serve(survivor).await);
    let outside = Outside {
        leases_unreadable: true,
        ..with_leases([leftover("wrk-1", &address)])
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
    assert_eq!(cloud.stranger().await.closed().await, Some(NOT_YET));

    // But the next request does, and gets the worker that has been running all the time
    cloud.set(|outside| outside.leases_unreadable = false);
    let (status, body) = finished(cloud.gateway.ask(false)).await;
    assert_eq!(status, 200, "{body}");
    cloud.set(|outside| assert!(outside.machines.is_empty()));
    assert_eq!(cloud.stranger().await.closed().await, Some(REFUSED));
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
