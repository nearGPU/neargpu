//! Plays standby nodes whose engines fail in different ways, and checks what the client, the other
//! nodes and the next request get to see.

use crate::{
    build_worker_control_router,
    coordinator::{MachineTiming, ScaleToZeroCoordinator},
    proxy::{
        PublicGatewayState, handle_anthropic_messages, handle_chat_completions, handle_list_models,
    },
};
use axum::{
    Json, Router,
    extract::{Path, Query},
    http::{HeaderMap, HeaderValue, StatusCode},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures_util::{SinkExt, StreamExt};
use neargpu_protocol::{
    DeploymentRecord, EngineKind, GatewayToNodeFrame, ModelEngineConfig, ModelRecord,
    NodeToGatewayFrame, ProviderKind, ProviderRecord, ResolvedDeploymentTopology,
};
use serde_json::{Value, json};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::{Message, client::IntoClientRequest},
};

/// How long a test waits for something that has to happen. Long, because a busy computer can be slow.
pub(crate) const PATIENCE: Duration = Duration::from_secs(20);
pub(crate) const KILLED: &str = "the engine stopped (signal: 9 (SIGKILL))";
/// The API key for all models. Every other one is for `model-1` alone.
pub(crate) const KEY_FOR_ALL: &str = "ngpu_sk_all";
const CHAT: &str = "/v1/chat/completions";
const MESSAGES: &str = "/v1/messages";

/// A deployment of `model-1` on one provider.
pub(crate) fn deployment_on(provider: ProviderRecord) -> ResolvedDeploymentTopology {
    ResolvedDeploymentTopology {
        deployment: DeploymentRecord {
            id: "dep-1".to_string(),
            model_id: "model-1".to_string(),
            provider_id: provider.id.clone(),
            fallback_provider_ids: vec![],
            instance_type: "gpu".to_string(),
            fallback_instance_types: vec![],
            min_replicas: 0,
            max_replicas: 1,
            max_concurrent_per_worker: 4,
            idle_timeout_sec: 300,
            status: "ready".to_string(),
        },
        model: ModelRecord {
            id: "model-1".to_string(),
            display_name: "Model 1".to_string(),
            hf_repo: "org/model-1".to_string(),
            s3_uri: "s3://weights/model-1".to_string(),
            format: "safetensors".to_string(),
            engine: EngineKind::Mlx,
            vram_required_mb: 1024,
            engine_config: ModelEngineConfig {
                context_length: 4096,
                tool_call_grammar: true,
                cache_reuse_tokens: 256,
                speculative_decoding: None,
                extra_args: vec![],
            },
        },
        provider,
        fallback_providers: vec![],
        lora_adapters: vec![],
    }
}

/// The part of a Control Plane that every request needs. It accepts any API key, and has a deployment like
/// this one for each of a few models.
pub(crate) fn control_plane_with(topology: ResolvedDeploymentTopology) -> Router {
    Router::new()
        .route(
            "/internal/verify-key",
            post(async |Json(asked): Json<Value>| {
                let everything = asked["token"] == KEY_FOR_ALL;
                Json(json!({
                    "valid": true,
                    "keyId": "key-1",
                    "allowedModels": [if everything { "*" } else { "model-1" }],
                    "providerId": null,
                }))
            }),
        )
        .route(
            "/internal/deployments/{model_id}",
            get(async move |Path(model_id): Path<String>, Query(asked)| {
                let known = ["model-1", "model-2", "org/model-1"].contains(&model_id.as_str());
                let topology = on_provider(topology, &asked).filter(|_| known);
                let mut topology = topology.ok_or(StatusCode::NOT_FOUND)?;
                topology.deployment.model_id.clone_from(&model_id);
                topology.model.id = model_id;
                Ok::<_, StatusCode>(Json(topology))
            }),
        )
        .route(
            "/internal/usage",
            post(|| async { (StatusCode::CREATED, Json(json!({ "id": "usage-1" }))) }),
        )
        .merge(catalog())
}

/// The two lists, for a caller with the internal secret. The entries have more than the Gateway needs.
fn catalog() -> Router {
    let models = json!({ "models": [
        { "id": "model-1", "engine": "mlx" },
        { "id": "model-2", "engine": "an-engine-of-tomorrow" },
        { "id": "org/model-1", "engine": "mlx" },
        { "id": "model-without-deployment", "engine": "mlx" },
    ] });
    let deployments = json!({ "deployments": [
        { "id": "dep-1", "modelId": "model-1", "providerId": "cloud", "fallbackProviderIds": ["other"] },
        { "id": "dep-2", "modelId": "model-1", "providerId": "other", "fallbackProviderIds": ["cloud", "macs"] },
        { "id": "dep-3", "modelId": "model-2", "providerId": "macs" },
        { "id": "dep-4", "modelId": "org/model-1", "providerId": "cloud", "fallbackProviderIds": [] },
    ] });
    let list = |list: Value| {
        get(async move |headers: HeaderMap| {
            let is_gateway = headers
                .get("x-internal-secret")
                .is_some_and(|it| it == "secret");
            is_gateway
                .then_some(Json(list))
                .ok_or(StatusCode::UNAUTHORIZED)
        })
    };
    Router::new()
        .route("/api/v1/models", list(models))
        .route("/api/v1/deployments", list(deployments))
}

/// The deployment on the provider that the question names, if it names one.
fn on_provider(
    mut topology: ResolvedDeploymentTopology,
    question: &HashMap<String, String>,
) -> Option<ResolvedDeploymentTopology> {
    // The Control Plane trims the name like JavaScript, for which U+FEFF is a space too
    let is_space = |c: char| c.is_whitespace() || c == '\u{feff}';
    let asked = question
        .get("providerId")
        .map(|id| id.trim_matches(is_space));
    if let Some(asked) = asked.filter(|id| !id.is_empty()) {
        let fallbacks = std::mem::take(&mut topology.fallback_providers);
        let mut providers = std::iter::once(topology.provider).chain(fallbacks);
        topology.provider = providers.find(|provider| provider.id == asked)?;
    }
    Some(topology)
}

/// Starts a server on this machine and returns its address.
pub(crate) async fn serve(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    address
}

/// A Gateway that serves `model-1`.
pub(crate) struct TestGateway {
    pub(crate) address: SocketAddr,
    pub(crate) coordinator: Arc<ScaleToZeroCoordinator>,
}

impl TestGateway {
    /// `endpoint_url` names the nodes that run the model, as in `gang://mac-0,mac-1`.
    async fn start(endpoint_url: &str) -> Self {
        let topology = deployment_on(ProviderRecord {
            id: "macs".to_string(),
            name: "Macs".to_string(),
            kind: ProviderKind::RemoteNode,
            endpoint_url: Some(endpoint_url.to_string()),
            region: "lan".to_string(),
            credentials: None,
            s3_endpoint_url: None,
        });
        let control_plane = control_plane_with(topology).route(
            "/internal/leases",
            get(|| async { Json(json!({ "leases": [] })) }),
        );
        Self::with_control_plane(control_plane, MachineTiming::from_env()).await
    }

    pub(crate) async fn with_control_plane(control_plane: Router, timing: MachineTiming) -> Self {
        let control_plane_url = format!("http://{}", serve(control_plane).await);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let coordinator = ScaleToZeroCoordinator::with_timing(
            control_plane_url.clone(),
            "secret".to_string(),
            format!("http://{address}"),
            "cluster-token".to_string(),
            timing,
        );
        let gateway = Router::new()
            .route(CHAT, post(handle_chat_completions))
            .route(MESSAGES, post(handle_anthropic_messages))
            .route("/v1/models", get(handle_list_models))
            .with_state(PublicGatewayState::new(Arc::clone(&coordinator)))
            .merge(build_worker_control_router(Arc::clone(&coordinator)));
        tokio::spawn(async move { axum::serve(listener, gateway).await });
        Self {
            address,
            coordinator,
        }
    }

    /// Opens a tunnel. The Gateway waits for a hello then.
    pub(crate) async fn connect(&self) -> Node {
        let mut request = format!("ws://{}/internal/tunnel", self.address)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("x-cluster-token", HeaderValue::from_static("cluster-token"));
        let socket = TcpStream::connect(self.address).await.unwrap();
        let (socket, _) = client_async(request, socket).await.unwrap();
        Node { socket }
    }

    async fn join(&self, node_id: &str) -> Node {
        let mut node = self.connect().await;
        node.send(NodeToGatewayFrame::StandbyHello {
            node_id: node_id.to_string(),
            hostname: format!("{node_id}.local"),
            vram_mb: 32768,
            peer_addr: Some("127.0.0.1".to_string()),
            rdma_device: None,
        })
        .await;
        self.until_free(node_id).await;
        node
    }

    /// Waits until a node is connected and runs no engine.
    async fn until_free(&self, node_id: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !self.nodes().await.contains(&(node_id.to_string(), false)) {
            assert!(Instant::now() < deadline, "{node_id} is missing or busy");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(crate) async fn is_warm(&self) -> bool {
        self.coordinator.has_warm_worker("model-1").await
    }

    /// The connected nodes, and whether each of them runs or starts an engine.
    async fn nodes(&self) -> Vec<(String, bool)> {
        let nodes = self.coordinator.tunnels.standby_snapshot().await;
        nodes.into_iter().map(|n| (n.node_id, n.busy)).collect()
    }

    pub(crate) fn ask(&self, stream: bool) -> JoinHandle<(u16, String)> {
        self.ask_at(CHAT, stream)
    }

    /// Sends one request and returns its status and the whole reply, once it has ended.
    fn ask_at(&self, path: &str, stream: bool) -> JoinHandle<(u16, String)> {
        let request = reqwest::Client::new()
            .post(format!("http://{}{path}", self.address))
            .bearer_auth("ngpu_sk_test")
            .json(&json!({
                "model": "model-1",
                "messages": [{ "role": "user", "content": "hello" }],
                "stream": stream,
            }));
        tokio::spawn(async move {
            let reply = request.send().await.unwrap();
            (reply.status().as_u16(), reply.text().await.unwrap())
        })
    }
}

pub(crate) async fn finished(reply: JoinHandle<(u16, String)>) -> (u16, String) {
    timeout(PATIENCE, reply)
        .await
        .expect("the client is still waiting")
        .unwrap()
}

/// The worker's end of a tunnel. The test decides what it answers.
pub(crate) struct Node {
    socket: WebSocketStream<TcpStream>,
}

/// A request of the Gateway to start an engine.
struct Spawn {
    request_id: String,
    worker_id: String,
}

impl Node {
    pub(crate) async fn send(&mut self, frame: NodeToGatewayFrame) {
        let text = serde_json::to_string(&frame).unwrap();
        self.socket.send(Message::Text(text.into())).await.unwrap();
    }

    /// Asks the Gateway for a sign of life and waits for it.
    pub(crate) async fn ping(&mut self) {
        let question = Message::Ping("still there?".into());
        self.socket.send(question).await.unwrap();
        let answer = async { while !self.socket.next().await.unwrap().unwrap().is_pong() {} };
        timeout(PATIENCE, answer).await.expect("no answer");
    }

    /// Waits for a sign of life that the Gateway sends without being asked.
    pub(crate) async fn expect_ping(&mut self) {
        let ping = async { while !self.socket.next().await.unwrap().unwrap().is_ping() {} };
        timeout(PATIENCE, ping).await.expect("no ping");
    }

    /// Waits until the Gateway ends the connection, and returns the status code that it gives as a reason.
    pub(crate) async fn closed(&mut self) -> Option<u16> {
        let end = async {
            loop {
                match self.socket.next().await {
                    Some(Ok(Message::Close(frame))) => break frame.map(|frame| frame.code.into()),
                    Some(Ok(_)) => {}
                    None | Some(Err(_)) => break None,
                }
            }
        };
        timeout(PATIENCE, end)
            .await
            .expect("the connection is still open")
    }

    async fn next(&mut self) -> GatewayToNodeFrame {
        let text = async {
            loop {
                if let Message::Text(text) = self.socket.next().await.unwrap().unwrap() {
                    break text;
                }
            }
        };
        let text = timeout(PATIENCE, text)
            .await
            .expect("the Gateway sent nothing");
        serde_json::from_str(&text).unwrap()
    }

    async fn expect_spawn(&mut self) -> Spawn {
        match self.next().await {
            GatewayToNodeFrame::SpawnEngine {
                request_id,
                worker_id,
                ..
            } => Spawn {
                request_id,
                worker_id,
            },
            other => panic!("expected SpawnEngine, got {other:?}"),
        }
    }

    async fn engine_ready(&mut self, spawn: &Spawn) {
        self.send(NodeToGatewayFrame::EngineReady {
            request_id: spawn.request_id.clone(),
            worker_id: spawn.worker_id.clone(),
            model_id: "model-1".to_string(),
        })
        .await;
    }

    async fn engine_failed(&mut self, spawn: &Spawn, message: &str) {
        self.send(NodeToGatewayFrame::EngineError {
            request_id: spawn.request_id.clone(),
            message: message.to_string(),
        })
        .await;
    }

    async fn engine_exited(&mut self, spawn: &Spawn) {
        self.send(NodeToGatewayFrame::EngineExited {
            worker_id: spawn.worker_id.clone(),
            message: KILLED.to_string(),
        })
        .await;
    }

    /// Waits for a chat request and returns the ID that its reply needs.
    pub(crate) async fn expect_request(&mut self) -> String {
        match self.next().await {
            GatewayToNodeFrame::HttpRequest { stream_id, .. } => stream_id,
            other => panic!("expected HttpRequest, got {other:?}"),
        }
    }

    pub(crate) async fn begin_reply(
        &mut self,
        stream_id: &str,
        status: u16,
        media_type: &str,
        text: &str,
    ) {
        self.send(NodeToGatewayFrame::HttpResponseHead {
            stream_id: stream_id.to_string(),
            status,
            content_type: media_type.to_string(),
            server: None,
        })
        .await;
        self.send(NodeToGatewayFrame::HttpResponseChunk {
            stream_id: stream_id.to_string(),
            chunk_b64: BASE64.encode(text),
        })
        .await;
    }

    /// Answers the next request with a complete reply that is not streamed.
    pub(crate) async fn answer_request(&mut self) {
        let stream_id = self.expect_request().await;
        self.begin_reply(&stream_id, 200, "application/json", "{}")
            .await;
        self.end_reply(stream_id).await;
    }

    async fn end_reply(&mut self, stream_id: String) {
        self.send(NodeToGatewayFrame::HttpResponseEnd {
            stream_id,
            error: None,
        })
        .await;
    }

    /// Waits until the Gateway wants the engine to stop, and returns the answer that it waits for.
    async fn expect_stop_request(&mut self) -> NodeToGatewayFrame {
        match self.next().await {
            GatewayToNodeFrame::StopEngine {
                request_id,
                worker_id,
            } => NodeToGatewayFrame::EngineStopped {
                request_id,
                worker_id,
            },
            other => panic!("expected StopEngine, got {other:?}"),
        }
    }

    async fn expect_stop(&mut self) {
        let stopped = self.expect_stop_request().await;
        self.send(stopped).await;
    }
}

#[tokio::test]
async fn a_gang_start_fails_right_after_its_first_failure() {
    let gateway = TestGateway::start("gang://mac-0,mac-1").await;
    let mut mac_0 = gateway.join("mac-0").await;
    let mut mac_1 = gateway.join("mac-1").await;

    // One member fails while the other one is still loading
    let reply = gateway.ask(true);
    let _still_loading = mac_0.expect_spawn().await;
    let spawn = mac_1.expect_spawn().await;
    mac_1.engine_failed(&spawn, "mlx-lm is not installed").await;
    tokio::join!(mac_0.expect_stop(), mac_1.expect_stop());
    let (_, body) = finished(reply).await;
    assert!(
        body.contains(
            "gang member 'mac-1' failed booting engine: mlx-lm is not installed; \
             still starting: 'mac-0'"
        ),
        "{body}"
    );
    assert!(gateway.nodes().await.iter().all(|(_, busy)| !busy));

    // One member breaks the other one. The first reason comes first.
    let reply = gateway.ask(false);
    let spawn_0 = mac_0.expect_spawn().await;
    let spawn_1 = mac_1.expect_spawn().await;
    mac_1.engine_failed(&spawn_1, "out of memory").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    mac_0.engine_failed(&spawn_0, "lost its peer").await;
    tokio::join!(mac_0.expect_stop(), mac_1.expect_stop());
    let (status, body) = finished(reply).await;
    assert!(status >= 500, "{status}");
    assert!(
        body.contains(
            "gang member 'mac-1' failed booting engine: out of memory; \
             gang member 'mac-0' failed booting engine: lost its peer"
        ),
        "{body}"
    );
}

#[tokio::test]
async fn a_gang_start_that_takes_too_long_names_the_late_member() {
    let gateway = TestGateway::start("gang://mac-0,mac-1").await;
    gateway
        .coordinator
        .tunnels
        .set_standby_spawn_timeout_ms(300);
    let mut mac_0 = gateway.join("mac-0").await;
    let mut mac_1 = gateway.join("mac-1").await;

    let reply = gateway.ask(false);
    let spawn = mac_0.expect_spawn().await;
    mac_0.engine_ready(&spawn).await;
    let _never_answered = mac_1.expect_spawn().await;
    tokio::join!(mac_0.expect_stop(), mac_1.expect_stop());
    let (_, body) = finished(reply).await;
    assert!(
        body.contains("timed out waiting for gang member 'mac-1' engine readiness"),
        "{body}"
    );
    assert!(!body.contains("mac-0"), "{body}");
}

#[tokio::test]
async fn a_single_node_is_told_to_stop_when_its_start_takes_too_long() {
    let gateway = TestGateway::start("node://mac-0").await;
    gateway
        .coordinator
        .tunnels
        .set_standby_spawn_timeout_ms(300);
    let mut mac_0 = gateway.join("mac-0").await;

    let reply = gateway.ask(false);
    let _never_answered = mac_0.expect_spawn().await;
    mac_0.expect_stop().await;
    let (_, body) = finished(reply).await;
    assert!(
        body.contains("timed out waiting for standby node 'mac-0' engine readiness"),
        "{body}"
    );
    assert_eq!(gateway.nodes().await, [("mac-0".to_string(), false)]);
}

#[tokio::test]
async fn a_gang_start_fails_when_a_member_that_was_ready_goes_away() {
    let gateway = TestGateway::start("gang://mac-0,mac-1").await;
    let mut mac_0 = gateway.join("mac-0").await;
    let mut mac_1 = gateway.join("mac-1").await;

    // Its engine stops while the other one is still loading
    let reply = gateway.ask(false);
    let _still_loading = mac_0.expect_spawn().await;
    let spawn = mac_1.expect_spawn().await;
    mac_1.engine_ready(&spawn).await;
    mac_1.engine_exited(&spawn).await;
    tokio::join!(mac_0.expect_stop(), mac_1.expect_stop());
    let (_, body) = finished(reply).await;
    assert!(
        body.contains(&format!(
            "gang member 'mac-1' failed booting engine: {KILLED}; still starting: 'mac-0'"
        )),
        "{body}"
    );
    assert!(!gateway.is_warm().await);

    // Its connection breaks, before and after it was ready
    for was_ready in [false, true] {
        let reply = gateway.ask(false);
        let _still_loading = mac_0.expect_spawn().await;
        let spawn = mac_1.expect_spawn().await;
        if was_ready {
            mac_1.engine_ready(&spawn).await;
        }
        drop(mac_1);
        mac_0.expect_stop().await;
        let (_, body) = finished(reply).await;
        assert!(
            body.contains(
                "(remote-node): gang member 'mac-1' failed booting engine: tunnel disconnected; \
                 still starting: 'mac-0'"
            ),
            "{body}"
        );
        mac_1 = gateway.join("mac-1").await;
    }
}

#[tokio::test]
async fn a_gang_starts_again_after_one_of_its_engines_stopped() {
    let gateway = TestGateway::start("gang://mac-0,mac-1").await;
    let mut mac_0 = gateway.join("mac-0").await;
    let mut mac_1 = gateway.join("mac-1").await;

    // The follower crashes while the client waits for its reply
    let reply = gateway.ask(false);
    let spawn_0 = mac_0.expect_spawn().await;
    let old_spawn = mac_1.expect_spawn().await;
    mac_0.engine_ready(&spawn_0).await;
    mac_1.engine_ready(&old_spawn).await;
    let _unanswered = mac_0.expect_request().await;
    mac_1.engine_exited(&old_spawn).await;
    mac_1.expect_stop().await;
    let stopped = mac_0.expect_stop_request().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !reply.is_finished(),
        "a client that tries again now finds mac-0 busy"
    );
    mac_0.send(stopped).await;
    let (status, body) = finished(reply).await;
    assert_eq!(status, 502);
    assert!(
        body.contains(&format!("standby node 'mac-1' failed: {KILLED}")),
        "{body}"
    );

    // The client tries again at once
    let reply = gateway.ask(false);
    let spawn_0 = mac_0.expect_spawn().await;
    let spawn_1 = mac_1.expect_spawn().await;
    mac_0.engine_ready(&spawn_0).await;
    mac_1.engine_ready(&spawn_1).await;
    mac_0.answer_request().await;
    assert_eq!(finished(reply).await, (200, "{}".to_string()));

    // A late report about the first engine changes nothing
    mac_1.engine_exited(&old_spawn).await;
    let reply = gateway.ask(false);
    mac_0.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
}

#[tokio::test]
async fn a_single_node_starts_again_after_its_engine_stopped() {
    let gateway = TestGateway::start("node://mac-0").await;
    let mut mac_0 = gateway.join("mac-0").await;

    for _ in 0..2 {
        let reply = gateway.ask(false);
        let spawn = mac_0.expect_spawn().await;
        mac_0.engine_ready(&spawn).await;
        mac_0.answer_request().await;
        assert_eq!(finished(reply).await.0, 200);

        mac_0.engine_exited(&spawn).await;
        mac_0.expect_stop().await;
        gateway.until_free("mac-0").await;
        assert!(!gateway.is_warm().await);
    }
}

#[tokio::test]
async fn a_worker_that_ended_during_its_start_gets_no_requests() {
    let gateway = TestGateway::start("node://mac-0").await;
    let mut mac_0 = gateway.join("mac-0").await;

    let reply = gateway.ask(false);
    let spawn = mac_0.expect_spawn().await;
    let (stopped, ()) = tokio::join!(
        gateway
            .coordinator
            .tunnels
            .stop_standby_worker(&spawn.worker_id),
        mac_0.expect_stop()
    );
    stopped.unwrap();
    mac_0.engine_ready(&spawn).await;
    let (_, body) = finished(reply).await;
    assert!(
        body.contains("an engine stopped right after its start"),
        "{body}"
    );
    assert!(!gateway.is_warm().await);
}

#[tokio::test]
async fn a_node_that_connects_anew_is_not_stopped_on_behalf_of_its_old_connection() {
    let gateway = TestGateway::start("node://mac-0").await;
    let mut old_connection = gateway.join("mac-0").await;
    let reply = gateway.ask(false);
    let spawn = old_connection.expect_spawn().await;
    old_connection.engine_ready(&spawn).await;
    old_connection.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);

    let mut new_connection = gateway.join("mac-0").await;
    drop(old_connection);
    let deadline = Instant::now() + PATIENCE;
    while gateway.is_warm().await {
        assert!(Instant::now() < deadline, "the old worker is still in use");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let _reply = gateway.ask(false);
    let _spawn = new_connection.expect_spawn().await;
}

/// The start and the end of a streamed reply on each endpoint, and the error that belongs there.
const STREAMS: [(&str, &str, &str, &str); 2] = [
    (
        CHAT,
        "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"error\":{\"message\":\"REASON\",\"type\":\"neargpu_gateway_error\"}}\n\n",
    ),
    (
        MESSAGES,
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\"}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        "event: error\ndata: \
         {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"REASON\"}}\n\n",
    ),
];

#[tokio::test]
async fn a_streamed_reply_ends_with_an_error_when_it_breaks_off() {
    let gateway = TestGateway::start("node://mac-0").await;
    let mut mac_0 = gateway.join("mac-0").await;

    for (path, start, end, error) in STREAMS {
        // The first reply wakes the engine and is cut short without an error
        let reply = gateway.ask_at(path, true);
        let spawn = mac_0.expect_spawn().await;
        mac_0.engine_ready(&spawn).await;
        let stream_id = mac_0.expect_request().await;
        mac_0
            .begin_reply(&stream_id, 200, "text/event-stream", start)
            .await;
        mac_0.end_reply(stream_id).await;
        let (_, text) = finished(reply).await;
        let closed = error.replace(
            "REASON",
            "the reply broke off: the engine closed the connection",
        );
        assert!(text.ends_with(&format!("{start}\n\n{closed}")), "{text}");

        // A complete one is passed on as it is
        let reply = gateway.ask_at(path, true);
        let stream_id = mac_0.expect_request().await;
        let complete = format!("{start}{end}");
        mac_0
            .begin_reply(&stream_id, 200, "text/event-stream", &complete)
            .await;
        mac_0.end_reply(stream_id).await;
        assert_eq!(finished(reply).await, (200, complete));

        // The engine crashes
        let reply = gateway.ask_at(path, true);
        let stream_id = mac_0.expect_request().await;
        mac_0
            .begin_reply(&stream_id, 200, "text/event-stream", start)
            .await;
        mac_0.engine_exited(&spawn).await;
        mac_0.expect_stop().await;
        let crashed = error.replace(
            "REASON",
            &format!("the reply broke off: standby node 'mac-0' failed: {KILLED}"),
        );
        assert_eq!(
            finished(reply).await,
            (200, format!("{start}\n\n{crashed}"))
        );
    }
}

#[tokio::test]
async fn a_streamed_request_gets_the_reason_when_it_wakes_an_engine_that_refuses_it() {
    let gateway = TestGateway::start("node://mac-0").await;
    let mut mac_0 = gateway.join("mac-0").await;

    for (body, reason) in [
        (r#"{"error":{"message":"too long"}}"#, "too long"),
        (r#"{"error":"too long"}"#, "too long"),
        ("sorry", "the engine answered with 400 Bad Request"),
    ] {
        for (path, _, _, error) in STREAMS {
            let reply = gateway.ask_at(path, true);
            let spawn = mac_0.expect_spawn().await;
            mac_0.engine_ready(&spawn).await;
            let stream_id = mac_0.expect_request().await;
            mac_0
                .begin_reply(&stream_id, 400, "application/json", body)
                .await;
            mac_0.end_reply(stream_id).await;
            let (_, text) = finished(reply).await;
            assert!(text.ends_with(&error.replace("REASON", reason)), "{text}");
            assert!(!text.contains(body), "{text}");

            // An engine that is awake answers for itself
            let reply = gateway.ask_at(path, true);
            let stream_id = mac_0.expect_request().await;
            mac_0
                .begin_reply(&stream_id, 400, "application/json", body)
                .await;
            mac_0.end_reply(stream_id).await;
            assert_eq!(finished(reply).await, (400, body.to_string()));

            mac_0.engine_exited(&spawn).await;
            mac_0.expect_stop().await;
            gateway.until_free("mac-0").await;
        }
    }

    // The engine does not start at all
    for (path, _, _, error) in STREAMS {
        let reply = gateway.ask_at(path, true);
        let spawn = mac_0.expect_spawn().await;
        mac_0.engine_failed(&spawn, "out of memory").await;
        mac_0.expect_stop().await;
        let (_, text) = finished(reply).await;
        let (before, after) = error.split_once("REASON").unwrap();
        assert!(text.contains(before) && text.ends_with(after), "{text}");
        assert!(
            text.contains("failed booting engine: out of memory"),
            "{text}"
        );
    }
}
