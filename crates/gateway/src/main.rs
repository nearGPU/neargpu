mod auth_cache;
mod coordinator;
mod proxy;
mod tunnel;

use anyhow::Result;
use auth_cache::AuthVerifier;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use coordinator::ScaleToZeroCoordinator;
use neargpu_protocol::{
    NodeHeartbeatRequest, NodeRegistrationRequest, NodeRegistrationResponse,
};
use proxy::{
    PublicGatewayState, handle_anthropic_count_tokens, handle_anthropic_messages,
    handle_chat_completions, handle_list_models,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::net::TcpListener;
use tracing::info;

fn extract_cluster_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-cluster-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
}

pub fn build_worker_control_router(coordinator: Arc<ScaleToZeroCoordinator>) -> Router {
    Router::new()
        .route(
            "/internal/bootstrap/{join_token}",
            get(
                |State(coord): State<Arc<ScaleToZeroCoordinator>>,
                 headers: HeaderMap,
                 Path(join_token): Path<String>| async move {
                    if !coord.verify_cluster_token(extract_cluster_token(&headers)) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    match coord.lookup_bootstrap(&join_token) {
                        Some(b) => (StatusCode::OK, Json(b)).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .route(
            "/internal/nodes/register",
            post(
                |State(coord): State<Arc<ScaleToZeroCoordinator>>,
                 headers: HeaderMap,
                 Json(req): Json<NodeRegistrationRequest>| async move {
                    if !coord.verify_cluster_token(extract_cluster_token(&headers)) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(NodeRegistrationResponse { accepted: false }),
                        )
                            .into_response();
                    }
                    match coord.register_node(req).await {
                        Ok(true) => (
                            StatusCode::OK,
                            Json(NodeRegistrationResponse { accepted: true }),
                        )
                            .into_response(),
                        Ok(false) => (
                            StatusCode::UNAUTHORIZED,
                            Json(NodeRegistrationResponse { accepted: false }),
                        )
                            .into_response(),
                        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                    }
                },
            ),
        )
        .route(
            "/internal/nodes/heartbeat",
            post(
                |State(coord): State<Arc<ScaleToZeroCoordinator>>,
                 headers: HeaderMap,
                 Json(req): Json<NodeHeartbeatRequest>| async move {
                    if !coord.verify_cluster_token(extract_cluster_token(&headers)) {
                        return StatusCode::UNAUTHORIZED;
                    }
                    coord.heartbeat(&req.model_id, &req.worker_id).await;
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/internal/fleet",
            get(
                |State(coord): State<Arc<ScaleToZeroCoordinator>>, headers: HeaderMap| async move {
                    if !coord.verify_cluster_token(extract_cluster_token(&headers)) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    Json(json!({
                        "workers": coord.fleet_snapshot().await,
                        "standbyNodes": coord.tunnels.standby_snapshot().await,
                    }))
                    .into_response()
                },
            ),
        )
        .route("/internal/tunnel", get(tunnel::handle_tunnel_ws_upgrade))
        .with_state(coordinator)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let public_addr =
        std::env::var("GATEWAY_PUBLIC_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let internal_addr =
        std::env::var("GATEWAY_INTERNAL_ADDR").unwrap_or_else(|_| "127.0.0.1:8081".to_string());
    let control_plane_url = std::env::var("CONTROL_PLANE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:3001".to_string());
    let internal_secret = std::env::var("INTERNAL_CONTROL_SECRET")
        .unwrap_or_else(|_| "dev-internal-gateway-secret".to_string());
    let cluster_token = std::env::var("GATEWAY_CLUSTER_TOKEN").ok();

    let gateway_control_url = std::env::var("GATEWAY_PUBLIC_CONTROL_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| format!("http://{internal_addr}"));

    let coordinator = ScaleToZeroCoordinator::new(
        control_plane_url.clone(),
        internal_secret.clone(),
        gateway_control_url.clone(),
        cluster_token,
    );
    let auth = Arc::new(AuthVerifier::new(
        control_plane_url.clone(),
        internal_secret.clone(),
    ));
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()?;

    let pub_state = PublicGatewayState {
        auth,
        coordinator: Arc::clone(&coordinator),
        http,
        control_plane_url,
        internal_secret,
    };

    // Mount authenticated `/internal/*` worker control routes onto public ingress as well so
    // remote GPU pods (RunPod, Akash, OpenStack, Prime Intellect, EC2) can register over HTTPS.
    let public_router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({ "status": "ok", "service": "neargpu-gateway" })) }),
        )
        .route("/v1/models", get(handle_list_models))
        .route("/v1/chat/completions", post(handle_chat_completions))
        .route("/v1/messages", post(handle_anthropic_messages))
        .route(
            "/v1/messages/count_tokens",
            post(handle_anthropic_count_tokens),
        )
        .with_state(pub_state)
        .merge(build_worker_control_router(Arc::clone(&coordinator)));

    let internal_router = build_worker_control_router(coordinator);

    let pub_listener = TcpListener::bind(&public_addr).await?;
    let int_listener = TcpListener::bind(&internal_addr).await?;

    info!(
        public_ingress = %format!("http://{public_addr}"),
        internal_control = %format!("http://{internal_addr}"),
        advertised_worker_control_url = %gateway_control_url,
        "Rust scale-to-zero inference gateway listening"
    );

    tokio::try_join!(
        axum::serve(pub_listener, public_router),
        axum::serve(int_listener, internal_router),
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::compute_prefix_hash;
    use neargpu_protocol::{EngineKind, ModelEngineConfig, WorkerBootstrapPayload};

    #[tokio::test]
    async fn remote_worker_control_routes_enforce_cluster_token_and_consume_join_token() {
        let coord = ScaleToZeroCoordinator::new(
            "http://127.0.0.1:3001".to_string(),
            "internal-sec".to_string(),
            "https://gw.example.com".to_string(),
            Some("cluster-secret-token-42".to_string()),
        );

        let join_token = "join-once-999".to_string();
        coord.seed_pending_join_for_test(
            join_token.clone(),
            WorkerBootstrapPayload {
                deployment_id: "dep-cloud".to_string(),
                model_id: "qwen-coder".to_string(),
                s3_uri: "s3://r2-weights/qwen.gguf".to_string(),
                s3_endpoint_url: Some("https://acct.r2.cloudflarestorage.com".to_string()),
                s3_region: "auto".to_string(),
                s3_access_key_id: Some("r2-id".to_string()),
                s3_secret_access_key: Some("r2-sec".to_string()),
                engine: EngineKind::LlamaServer,
                engine_config: ModelEngineConfig {
                    context_length: 32768,
                    tool_call_grammar: true,
                    cache_reuse_tokens: 256,
                    extra_args: vec![],
                },
                gateway_control_url: "https://gw.example.com".to_string(),
                join_token: join_token.clone(),
                cluster_token: Some("cluster-secret-token-42".to_string()),
            },
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_worker_control_router(Arc::clone(&coord));
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let reg_payload = NodeRegistrationRequest {
            worker_id: "wrk-cloud-1".to_string(),
            provider_instance_id: "pod-123".to_string(),
            deployment_id: "dep-cloud".to_string(),
            model_id: "qwen-coder".to_string(),
            inference_base_url: "http://10.0.0.5:8080".to_string(),
            join_token: join_token.clone(),
        };

        // 1. Missing x-cluster-token -> 401 Unauthorized (and does NOT consume join_token)
        let missing_tok_res = client
            .post(format!("http://{addr}/internal/nodes/register"))
            .json(&reg_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(missing_tok_res.status(), reqwest::StatusCode::UNAUTHORIZED);

        // 2. Wrong x-cluster-token -> 401 Unauthorized
        let wrong_tok_res = client
            .post(format!("http://{addr}/internal/nodes/register"))
            .header("x-cluster-token", "wrong-token")
            .json(&reg_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_tok_res.status(), reqwest::StatusCode::UNAUTHORIZED);

        // 3. Valid x-cluster-token + valid join_token -> 200 OK
        let valid_res = client
            .post(format!("http://{addr}/internal/nodes/register"))
            .header("x-cluster-token", "cluster-secret-token-42")
            .json(&reg_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(valid_res.status(), reqwest::StatusCode::OK);
        assert!(coord.has_warm_worker("qwen-coder").await);

        // 4. Replaying consumed one-time join_token -> 401 Unauthorized
        let replay_res = client
            .post(format!("http://{addr}/internal/nodes/register"))
            .header("x-cluster-token", "cluster-secret-token-42")
            .json(&reg_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(replay_res.status(), reqwest::StatusCode::UNAUTHORIZED);

        srv.abort();
    }

    #[test]
    fn prefix_hash_is_deterministic_for_identical_conversation_prefixes() {
        let p1 = json!({
            "model": "qwen-coder",
            "tools": [{ "name": "read_file" }],
            "messages": [
                { "role": "system", "content": "You are a coding assistant." },
                { "role": "user", "content": "Inspect Cargo.toml" },
                { "role": "assistant", "content": "Turn 1" }
            ]
        });
        let p2 = json!({
            "model": "qwen-coder",
            "tools": [{ "name": "read_file" }],
            "messages": [
                { "role": "system", "content": "You are a coding assistant." },
                { "role": "user", "content": "Inspect Cargo.toml" },
                { "role": "assistant", "content": "Turn 1" },
                { "role": "user", "content": "Turn 2 follow-up" }
            ]
        });
        assert_eq!(compute_prefix_hash(&p1), compute_prefix_hash(&p2));
    }

    #[tokio::test]
    async fn standby_websocket_tunnel_wakes_engine_streams_sse_and_stops_on_idle() {
        use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
        use futures_util::{SinkExt, StreamExt};
        use neargpu_protocol::{GatewayToNodeFrame, NodeToGatewayFrame};
        use tokio::net::TcpStream;
        use tokio_tungstenite::{
            client_async,
            tungstenite::{client::IntoClientRequest, protocol::Message},
        };

        // 1. Mock Control Plane resolving a `remote-node` deployment with 1s idle timeout
        let cp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cp_addr = cp_listener.local_addr().unwrap();
        let cp_app = Router::new()
            .route(
                "/internal/verify-key",
                post(|| async {
                    Json(json!({
                        "valid": true,
                        "keyId": "key-tunnel-test",
                        "allowedModels": ["qwen-coder"]
                    }))
                }),
            )
            .route(
                "/internal/deployments/{model_id}",
                get(|| async {
                    Json(json!({
                        "deployment": {
                            "id": "dep-remote-mac",
                            "modelId": "qwen-coder",
                            "providerId": "mac-studio",
                            "fallbackProviderIds": [],
                            "instanceType": "apple-silicon",
                            "minReplicas": 0,
                            "maxReplicas": 1,
                            "maxConcurrentPerWorker": 4,
                            "idleTimeoutSec": 1,
                            "status": "scaled_to_zero"
                        },
                        "model": {
                            "id": "qwen-coder",
                            "displayName": "Qwen3",
                            "hfRepo": "unsloth/Qwen3",
                            "s3Uri": "s3://w/qwen.gguf",
                            "format": "gguf",
                            "engine": "llama-server",
                            "vramRequiredMb": 4096,
                            "engineConfig": {
                                "contextLength": 8192,
                                "toolCallGrammar": true,
                                "cacheReuseTokens": 256,
                                "extraArgs": []
                            }
                        },
                        "provider": {
                            "id": "mac-studio",
                            "name": "Mac Studio Standby",
                            "kind": "remote-node",
                            "endpointUrl": null,
                            "region": "lan",
                            "credentials": null,
                            "s3EndpointUrl": null
                        },
                        "fallbackProviders": []
                    }))
                }),
            )
            .route(
                "/internal/usage",
                post(|| async { (StatusCode::CREATED, Json(json!({ "id": "u-tun" }))) }),
            );
        let cp_srv = tokio::spawn(async move {
            let _ = axum::serve(cp_listener, cp_app).await;
        });

        // 2. Start Gateway with public + worker control routes
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let cp_url = format!("http://{cp_addr}");
        let coord = ScaleToZeroCoordinator::new(
            cp_url.clone(),
            "sec".to_string(),
            format!("http://{gw_addr}"),
            Some("cluster-tok-ws".to_string()),
        );
        let pub_state = PublicGatewayState {
            auth: Arc::new(AuthVerifier::new(cp_url, "sec".to_string())),
            coordinator: Arc::clone(&coord),
            http: reqwest::Client::new(),
            control_plane_url: format!("http://{cp_addr}"),
            internal_secret: "sec".to_string(),
        };
        let gw_app = Router::new()
            .route("/v1/chat/completions", post(handle_chat_completions))
            .with_state(pub_state)
            .merge(build_worker_control_router(Arc::clone(&coord)));
        let gw_srv = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gw_app).await;
        });

        // 3. Reject unauthenticated HTTP and WebSocket upgrade attempts on /internal/tunnel
        let unauth_res = reqwest::Client::new()
            .get(format!("http://{gw_addr}/internal/tunnel"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth_res.status(), reqwest::StatusCode::UNAUTHORIZED);

        let unauth_ws_req = format!("ws://{gw_addr}/internal/tunnel")
            .into_client_request()
            .unwrap();
        let unauth_tcp = TcpStream::connect(gw_addr).await.unwrap();
        let unauth_ws_err = client_async(unauth_ws_req, unauth_tcp).await.unwrap_err();
        assert!(
            unauth_ws_err.to_string().contains("401"),
            "expected 401 on unauthenticated WebSocket upgrade, got {unauth_ws_err}"
        );

        // 4. Connect simulated remote Mac standby node via outbound WebSocket
        let ws_url = format!("ws://{gw_addr}/internal/tunnel");
        let mut ws_req = ws_url.into_client_request().unwrap();
        ws_req.headers_mut().insert(
            "x-cluster-token",
            axum::http::HeaderValue::from_static("cluster-tok-ws"),
        );
        let tcp = TcpStream::connect(gw_addr).await.unwrap();
        let (ws_stream, _) = client_async(ws_req, tcp).await.unwrap();
        let (mut ws_sink, mut ws_rx) = ws_stream.split();

        let hello = serde_json::to_string(&NodeToGatewayFrame::StandbyHello {
            node_id: "mac-studio-2".to_string(),
            hostname: "mac-studio.local".to_string(),
            vram_mb: 65536,
        })
        .unwrap();
        ws_sink.send(Message::Text(hello.into())).await.unwrap();

        let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel::<String>();
        let node_task = tokio::spawn(async move {
            let mut stopped_tx_opt = Some(stopped_tx);
            while let Some(Ok(msg)) = ws_rx.next().await {
                match msg {
                    Message::Text(txt) => {
                        let frame: GatewayToNodeFrame = serde_json::from_str(&txt).unwrap();
                        match frame {
                            GatewayToNodeFrame::SpawnEngine {
                                request_id,
                                worker_id,
                                bootstrap,
                            } => {
                                let ready = serde_json::to_string(&NodeToGatewayFrame::EngineReady {
                                    request_id,
                                    worker_id,
                                    model_id: bootstrap.model_id,
                                })
                                .unwrap();
                                ws_sink.send(Message::Text(ready.into())).await.unwrap();
                            }
                            GatewayToNodeFrame::HttpRequest { stream_id, .. } => {
                                let head =
                                    serde_json::to_string(&NodeToGatewayFrame::HttpResponseHead {
                                        stream_id: stream_id.clone(),
                                        status: 200,
                                        content_type: "text/event-stream".to_string(),
                                    })
                                    .unwrap();
                                ws_sink.send(Message::Text(head.into())).await.unwrap();

                                let sse_payload = concat!(
                                    "data: {\"choices\":[{\"delta\":{\"content\":\"REMOTE_MAC_OK\"}}]}\n\n",
                                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":31,\"completion_tokens\":6}}\n\n",
                                    "data: [DONE]\n\n"
                                );
                                let chunk =
                                    serde_json::to_string(&NodeToGatewayFrame::HttpResponseChunk {
                                        stream_id: stream_id.clone(),
                                        chunk_b64: BASE64.encode(sse_payload.as_bytes()),
                                    })
                                    .unwrap();
                                ws_sink.send(Message::Text(chunk.into())).await.unwrap();

                                let end =
                                    serde_json::to_string(&NodeToGatewayFrame::HttpResponseEnd {
                                        stream_id,
                                        error: None,
                                    })
                                    .unwrap();
                                ws_sink.send(Message::Text(end.into())).await.unwrap();
                            }
                            GatewayToNodeFrame::StopEngine {
                                request_id,
                                worker_id,
                            } => {
                                let stopped =
                                    serde_json::to_string(&NodeToGatewayFrame::EngineStopped {
                                        request_id,
                                        worker_id: worker_id.clone(),
                                    })
                                    .unwrap();
                                ws_sink.send(Message::Text(stopped.into())).await.unwrap();
                                if let Some(tx) = stopped_tx_opt.take() {
                                    let _ = tx.send(worker_id);
                                }
                            }
                        }
                    }
                    Message::Ping(p) => {
                        let _ = ws_sink.send(Message::Pong(p)).await;
                    }
                    _ => {}
                }
            }
        });

        // Wait briefly for StandbyHello registration
        for _ in 0..20 {
            if !coord.tunnels.standby_snapshot().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(coord.tunnels.standby_snapshot().await.len(), 1);

        // 5. Send cold-start streaming completion -> wakes standby Mac over WebSocket & streams SSE back!
        let chat_res = reqwest::Client::new()
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_tunnel")
            .json(&json!({
                "model": "qwen-coder",
                "stream": true,
                "messages": [{ "role": "user", "content": "Hello remote Mac!" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(chat_res.status(), reqwest::StatusCode::OK);
        let sse_text = chat_res.text().await.unwrap();
        assert!(sse_text.contains(": keepalive"));
        assert!(sse_text.contains("REMOTE_MAC_OK"));

        // 6. Wait for 1s idle timeout -> Gateway sends StopEngine over WebSocket & standby returns to busy=false
        let stopped_worker_id = tokio::time::timeout(Duration::from_secs(4), stopped_rx)
            .await
            .expect("timed out waiting for StopEngine over WebSocket")
            .unwrap();
        assert!(stopped_worker_id.starts_with("wrk-standby-"));

        tokio::time::sleep(Duration::from_millis(50)).await;
        let snap = coord.tunnels.standby_snapshot().await;
        assert_eq!(snap.len(), 1);
        assert!(!snap[0].busy);

        node_task.abort();
        gw_srv.abort();
        cp_srv.abort();
    }
}
