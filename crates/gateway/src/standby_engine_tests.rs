//! Plays standby nodes whose engines fail in different ways, and checks what the client, the other
//! nodes and the next request get to see.

use crate::{
    auth_cache::AuthVerifier,
    build_worker_control_router,
    coordinator::ScaleToZeroCoordinator,
    proxy::{PublicGatewayState, handle_chat_completions},
};
use axum::{
    Json, Router,
    http::{HeaderValue, StatusCode},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use neargpu_protocol::{
    DeploymentRecord, EngineKind, GatewayToNodeFrame, ModelEngineConfig, ModelRecord,
    NodeToGatewayFrame, ProviderKind, ProviderRecord, ResolvedDeploymentTopology,
};
use serde_json::json;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::{Message, client::IntoClientRequest},
};

const PATIENCE: Duration = Duration::from_secs(5);

/// A Gateway that serves one model on standby nodes.
struct TestGateway {
    address: SocketAddr,
    coordinator: Arc<ScaleToZeroCoordinator>,
}

impl TestGateway {
    /// `endpoint_url` names the nodes that run the model, as in `gang://mac-0,mac-1`.
    async fn start(endpoint_url: &str) -> Self {
        let topology = ResolvedDeploymentTopology {
            deployment: DeploymentRecord {
                id: "dep-1".to_string(),
                model_id: "model-1".to_string(),
                provider_id: "macs".to_string(),
                fallback_provider_ids: vec![],
                instance_type: "standby".to_string(),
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
            provider: ProviderRecord {
                id: "macs".to_string(),
                name: "Macs".to_string(),
                kind: ProviderKind::RemoteNode,
                endpoint_url: Some(endpoint_url.to_string()),
                region: "lan".to_string(),
                credentials: None,
                s3_endpoint_url: None,
            },
            fallback_providers: vec![],
            lora_adapters: vec![],
        };
        let control_plane = Router::new()
            .route(
                "/internal/verify-key",
                post(|| async {
                    Json(json!({
                        "valid": true,
                        "keyId": "key-1",
                        "allowedModels": ["model-1"],
                        "providerId": null,
                    }))
                }),
            )
            .route(
                "/internal/deployments/{model_id}",
                get(move || async move { Json(topology) }),
            )
            .route(
                "/internal/leases",
                get(|| async { Json(json!({ "leases": [] })) }),
            )
            .route(
                "/internal/usage",
                post(|| async { (StatusCode::CREATED, Json(json!({ "id": "usage-1" }))) }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control_plane_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, control_plane).await });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let coordinator = ScaleToZeroCoordinator::new(
            control_plane_url.clone(),
            "secret".to_string(),
            format!("http://{address}"),
            Some("cluster-token".to_string()),
        );
        let gateway = Router::new()
            .route("/v1/chat/completions", post(handle_chat_completions))
            .with_state(PublicGatewayState {
                auth: Arc::new(AuthVerifier::new(
                    control_plane_url.clone(),
                    "secret".to_string(),
                )),
                coordinator: Arc::clone(&coordinator),
                http: reqwest::Client::new(),
                control_plane_url,
                internal_secret: "secret".to_string(),
            })
            .merge(build_worker_control_router(Arc::clone(&coordinator)));
        tokio::spawn(async move { axum::serve(listener, gateway).await });
        Self {
            address,
            coordinator,
        }
    }

    async fn join(&self, node_id: &str) -> Node {
        let mut request = format!("ws://{}/internal/tunnel", self.address)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("x-cluster-token", HeaderValue::from_static("cluster-token"));
        let socket = TcpStream::connect(self.address).await.unwrap();
        let (socket, _) = client_async(request, socket).await.unwrap();
        let mut node = Node { socket };
        node.send(NodeToGatewayFrame::StandbyHello {
            node_id: node_id.to_string(),
            hostname: format!("{node_id}.local"),
            vram_mb: 32768,
            peer_addr: Some("127.0.0.1".to_string()),
            rdma_device: None,
        })
        .await;
        let deadline = Instant::now() + PATIENCE;
        while !self.nodes().await.iter().any(|(id, _)| id == node_id) {
            assert!(Instant::now() < deadline, "{node_id} did not join");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        node
    }

    /// The connected nodes, and whether each of them runs or starts an engine.
    async fn nodes(&self) -> Vec<(String, bool)> {
        let nodes = self.coordinator.tunnels.standby_snapshot().await;
        nodes.into_iter().map(|n| (n.node_id, n.busy)).collect()
    }

    /// Sends one chat request and returns its status and the whole reply, once it is complete.
    fn ask(&self, stream: bool) -> JoinHandle<(u16, String)> {
        let request = reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", self.address))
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

async fn finished(reply: JoinHandle<(u16, String)>) -> (u16, String) {
    timeout(PATIENCE, reply)
        .await
        .expect("the client is still waiting")
        .unwrap()
}

/// The worker's end of a tunnel. The test decides what it answers.
struct Node {
    socket: WebSocketStream<TcpStream>,
}

/// A request of the Gateway to start an engine.
struct Spawn {
    request_id: String,
    worker_id: String,
}

impl Node {
    async fn send(&mut self, frame: NodeToGatewayFrame) {
        let text = serde_json::to_string(&frame).unwrap();
        self.socket.send(Message::Text(text.into())).await.unwrap();
    }

    async fn next(&mut self) -> GatewayToNodeFrame {
        loop {
            let message = timeout(PATIENCE, self.socket.next())
                .await
                .expect("the Gateway sent nothing");
            if let Message::Text(text) = message.unwrap().unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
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

    async fn expect_stop(&mut self) {
        match self.next().await {
            GatewayToNodeFrame::StopEngine {
                request_id,
                worker_id,
            } => {
                self.send(NodeToGatewayFrame::EngineStopped {
                    request_id,
                    worker_id,
                })
                .await;
            }
            other => panic!("expected StopEngine, got {other:?}"),
        }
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
