mod auth_cache;
#[cfg(test)]
mod cloud_machine_tests;
mod coordinator;
#[cfg(test)]
mod name_tests;
mod proxy;
#[cfg(test)]
mod standby_engine_tests;
mod tunnel;

use anyhow::{Result, bail};
use auth_cache::AuthVerifier;
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use coordinator::ScaleToZeroCoordinator;
use neargpu_protocol::{NodeHeartbeatRequest, NodeRegistrationRequest, NodeRegistrationResponse};
use proxy::{
    PublicGatewayState, handle_anthropic_count_tokens, handle_anthropic_messages,
    handle_chat_completions, handle_list_models,
};
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{io::AsyncReadExt, net::TcpListener, sync::mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tracing::info;

/// The token that every worker has to send, from the value of `GATEWAY_CLUSTER_TOKEN`.
fn required_cluster_token(value: Option<&str>) -> Result<String> {
    match value.map(str::trim) {
        Some(token) if !token.is_empty() => Ok(token.to_string()),
        _ => bail!(
            "GATEWAY_CLUSTER_TOKEN is missing. Set it to a random value, for example from `openssl rand -hex 32`, and give the workers the same one. Without it, anyone who can reach this Gateway could join as a worker and read prompts. See docs/local-development.md."
        ),
    }
}

fn extract_cluster_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-cluster-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
}

fn is_safe_overflow_bucket(bucket: &str) -> bool {
    !bucket.is_empty()
        && !bucket.starts_with('.')
        && !bucket.ends_with('.')
        && !bucket.contains("..")
        && bucket
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn is_safe_overflow_shard_name(shard_file: &str) -> bool {
    !shard_file.is_empty()
        && !shard_file.starts_with('.')
        && !shard_file.contains('/')
        && !shard_file.contains('\\')
        && !shard_file.contains("..")
        && !shard_file.contains('\0')
        && shard_file.contains(".part.")
}

async fn handle_get_overflow_shard(
    coord: Arc<ScaleToZeroCoordinator>,
    overflow_root: PathBuf,
    headers: HeaderMap,
    bucket: String,
    shard_file: String,
) -> Response {
    if !coord.verify_cluster_token(extract_cluster_token(&headers)) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !is_safe_overflow_bucket(&bucket) || !is_safe_overflow_shard_name(&shard_file) {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let Ok(canon_root) = tokio::fs::canonicalize(&overflow_root).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let candidate = overflow_root.join(&bucket).join(&shard_file);
    let Ok(canon_file) = tokio::fs::canonicalize(&candidate).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !canon_file.starts_with(&canon_root) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(meta) = tokio::fs::metadata(&canon_file).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !meta.is_file() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(mut file) = tokio::fs::File::open(&canon_file).await else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let len = meta.len();
    let (tx, rx) = mpsc::channel::<std::result::Result<Bytes, std::io::Error>>(8);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if tx
                        .send(Ok(Bytes::copy_from_slice(&buf[..n])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err)).await;
                    break;
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, len.to_string())
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub fn build_worker_control_router(coordinator: Arc<ScaleToZeroCoordinator>) -> Router {
    let overflow_dir = PathBuf::from(
        std::env::var("GATEWAY_S3_OVERFLOW_DIR")
            .unwrap_or_else(|_| ".data/s3-overflow".to_string()),
    );
    build_worker_control_router_with_overflow_dir(coordinator, overflow_dir)
}

pub fn build_worker_control_router_with_overflow_dir(
    coordinator: Arc<ScaleToZeroCoordinator>,
    overflow_dir: PathBuf,
) -> Router {
    Router::new()
        .route(
            "/internal/s3-overflow/{bucket}/{shard_file}",
            get(
                move |State(coord): State<Arc<ScaleToZeroCoordinator>>,
                      headers: HeaderMap,
                      Path((bucket, shard_file)): Path<(String, String)>| {
                    let root = overflow_dir.clone();
                    async move {
                        handle_get_overflow_shard(coord, root, headers, bucket, shard_file).await
                    }
                },
            ),
        )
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
                        "cloudMachines": coord.cloud_machine_snapshot(),
                        "failedAttempts": coord.failed_attempts().await,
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
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let public_addr =
        std::env::var("GATEWAY_PUBLIC_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let internal_addr =
        std::env::var("GATEWAY_INTERNAL_ADDR").unwrap_or_else(|_| "127.0.0.1:8081".to_string());
    let control_plane_url =
        std::env::var("CONTROL_PLANE_URL").unwrap_or_else(|_| "http://127.0.0.1:3001".to_string());
    let internal_secret = std::env::var("INTERNAL_CONTROL_SECRET")
        .unwrap_or_else(|_| "dev-internal-gateway-secret".to_string());
    let cluster_token =
        required_cluster_token(std::env::var("GATEWAY_CLUSTER_TOKEN").ok().as_deref())?;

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
        .connect_timeout(Duration::from_secs(15))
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
    use neargpu_protocol::{
        EngineKind, ModelEngineConfig, PersistedWorkerLease, WorkerBootstrapPayload,
    };

    /// Waits until a stand-in Control Plane has a single lease, and returns it. The Gateway writes and
    /// deletes leases on the side, as soon as the provider has answered.
    async fn only_lease(
        leases: &tokio::sync::Mutex<Vec<PersistedWorkerLease>>,
    ) -> PersistedWorkerLease {
        for _ in 0..100 {
            if let [lease] = leases.lock().await.as_slice() {
                return lease.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} leases", leases.lock().await.len());
    }

    #[tokio::test]
    async fn remote_worker_control_routes_enforce_cluster_token_and_consume_join_token() {
        let coord = ScaleToZeroCoordinator::new(
            "http://127.0.0.1:3001".to_string(),
            "internal-sec".to_string(),
            "https://gw.example.com".to_string(),
            "cluster-secret-token-42".to_string(),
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
                vram_required_mb: 4096,
                engine_config: ModelEngineConfig {
                    context_length: 32768,
                    tool_call_grammar: true,
                    cache_reuse_tokens: 256,
                    speculative_decoding: None,
                    extra_args: vec![],
                },
                lora_adapters: vec![],
                gateway_control_url: "https://gw.example.com".to_string(),
                join_token: join_token.clone(),
                worker_id: None,
                idle_timeout_sec: None,
                cluster_token: Some("cluster-secret-token-42".to_string()),
                gang: None,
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

        // 3. The address of another worker's tunnel -> 401 Unauthorized (and does NOT consume join_token)
        let mut foreign_tunnel = reg_payload.clone();
        foreign_tunnel.inference_base_url = "tunnel://wrk-2".to_string();
        let foreign_tunnel_res = client
            .post(format!("http://{addr}/internal/nodes/register"))
            .header("x-cluster-token", "cluster-secret-token-42")
            .json(&foreign_tunnel)
            .send()
            .await
            .unwrap();
        assert_eq!(
            foreign_tunnel_res.status(),
            reqwest::StatusCode::UNAUTHORIZED
        );

        // 4. Valid x-cluster-token + valid join_token -> 200 OK
        let valid_res = client
            .post(format!("http://{addr}/internal/nodes/register"))
            .header("x-cluster-token", "cluster-secret-token-42")
            .json(&reg_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(valid_res.status(), reqwest::StatusCode::OK);
        assert!(coord.has_warm_worker("qwen-coder").await);

        // 5. Replaying consumed one-time join_token -> 401 Unauthorized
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
        // 1. OpenAI with system role: Turn 1 == Turn 2 == Turn 3
        let oai_turn1 = json!({
            "model": "qwen-coder",
            "tools": [{ "name": "read_file" }],
            "messages": [
                { "role": "system", "content": "You are a coding assistant." },
                { "role": "user", "content": "Inspect Cargo.toml" }
            ]
        });
        let oai_turn2 = json!({
            "model": "qwen-coder",
            "tools": [{ "name": "read_file" }],
            "messages": [
                { "role": "system", "content": "You are a coding assistant." },
                { "role": "user", "content": "Inspect Cargo.toml" },
                { "role": "assistant", "content": "Turn 1" },
                { "role": "user", "content": "Turn 2 follow-up" }
            ]
        });
        assert_eq!(
            compute_prefix_hash(&oai_turn1),
            compute_prefix_hash(&oai_turn2)
        );

        // 2. Anthropic /v1/messages (top-level `system`, `messages` starts with `"user"`): Turn 1 == Turn 2
        let anth_turn1 = json!({
            "model": "qwen-coder",
            "system": "You are a coding assistant.",
            "tools": [{ "name": "read_file" }],
            "messages": [
                { "role": "user", "content": "Inspect Cargo.toml" }
            ]
        });
        let anth_turn2 = json!({
            "model": "qwen-coder",
            "system": "You are a coding assistant.",
            "tools": [{ "name": "read_file" }],
            "messages": [
                { "role": "user", "content": "Inspect Cargo.toml" },
                { "role": "assistant", "content": [{ "type": "text", "text": "Turn 1" }] },
                { "role": "user", "content": [{ "type": "tool_result", "content": "ok" }] }
            ]
        });
        assert_eq!(
            compute_prefix_hash(&anth_turn1),
            compute_prefix_hash(&anth_turn2)
        );

        // 3. Systemless OpenAI conversation: Turn 1 == Turn 2, while a different session task hashes differently
        let no_sys_turn1 = json!({
            "model": "qwen-coder",
            "messages": [{ "role": "user", "content": "Write unit tests" }]
        });
        let no_sys_turn2 = json!({
            "model": "qwen-coder",
            "messages": [
                { "role": "user", "content": "Write unit tests" },
                { "role": "assistant", "content": "Sure" },
                { "role": "user", "content": "Now run cargo test" }
            ]
        });
        let other_session = json!({
            "model": "qwen-coder",
            "messages": [{ "role": "user", "content": "Refactor database schema" }]
        });
        assert_eq!(
            compute_prefix_hash(&no_sys_turn1),
            compute_prefix_hash(&no_sys_turn2)
        );
        assert_ne!(
            compute_prefix_hash(&no_sys_turn1),
            compute_prefix_hash(&other_session)
        );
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
            "cluster-tok-ws".to_string(),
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
            peer_addr: None,
            rdma_device: None,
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
                                let ready =
                                    serde_json::to_string(&NodeToGatewayFrame::EngineReady {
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
                                        server: None,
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
                            GatewayToNodeFrame::CancelHttpRequest { .. } => {}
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

    #[tokio::test]
    async fn autoscaling_prefers_standby_remote_node_bursts_to_cloud_fallback_and_caps_at_max_replicas()
     {
        use axum::routing::delete;
        use base64::Engine as _;
        use futures_util::{SinkExt, StreamExt};
        use neargpu_protocol::{
            DeploymentRecord, GatewayToNodeFrame, ModelRecord, NodeToGatewayFrame,
            PersistedWorkerLease, ProviderKind, ProviderRecord, ProviderRuntimeCredentials,
            ResolvedDeploymentTopology,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpStream;
        use tokio::sync::Mutex;
        use tokio_tungstenite::{
            client_async,
            tungstenite::{Message, client::IntoClientRequest},
        };

        // 1. Mock broken primary cloud fallback (returns HTTP 500 on POST /pods)
        let broken_calls = Arc::new(AtomicUsize::new(0));
        let broken_calls_h = Arc::clone(&broken_calls);
        let broken_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let broken_addr = broken_listener.local_addr().unwrap();
        let broken_srv = tokio::spawn(async move {
            let app = Router::new().route(
                "/pods",
                post(move || {
                    let c = Arc::clone(&broken_calls_h);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        StatusCode::INTERNAL_SERVER_ERROR
                    }
                }),
            );
            let _ = axum::serve(broken_listener, app).await;
        });

        // 2. Mock healthy secondary cloud fallback (RunPod REST v1) + simulated cloud worker HTTP server
        let cloud_wrk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cloud_wrk_addr = cloud_wrk_listener.local_addr().unwrap();
        let cloud_wrk_srv = tokio::spawn(async move {
            let app = Router::new()
                .route("/health", get(|| async { StatusCode::OK }))
                .route(
                    "/v1/chat/completions",
                    post(|| async { Json(json!({ "ok": true })) }),
                );
            let _ = axum::serve(cloud_wrk_listener, app).await;
        });

        let spawned_pods = Arc::new(AtomicUsize::new(0));
        let terminated_pods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let spawned_pods_h = Arc::clone(&spawned_pods);
        let terminated_pods_h = Arc::clone(&terminated_pods);

        let runpod_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runpod_addr = runpod_listener.local_addr().unwrap();
        let runpod_srv = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/pods",
                    post(move |Json(payload): Json<serde_json::Value>| {
                        let count = spawned_pods_h.fetch_add(1, Ordering::SeqCst) + 1;
                        let pod_id = format!("pod_overflow_{count}");
                        let pod_id_reg = pod_id.clone();
                        let bootstrap_str = payload["env"]["WORKER_BOOTSTRAP_JSON"]
                            .as_str()
                            .unwrap()
                            .to_string();
                        let bootstrap: WorkerBootstrapPayload =
                            serde_json::from_str(&bootstrap_str).unwrap();
                        let worker_base = format!("http://{cloud_wrk_addr}");

                        tokio::spawn(async move {
                            let mut req = reqwest::Client::new()
                                .post(format!(
                                    "{}/internal/nodes/register",
                                    bootstrap.gateway_control_url
                                ))
                                .json(&NodeRegistrationRequest {
                                    worker_id: format!("wrk-cloud-{count}"),
                                    provider_instance_id: pod_id_reg,
                                    deployment_id: bootstrap.deployment_id,
                                    model_id: bootstrap.model_id,
                                    inference_base_url: worker_base,
                                    join_token: bootstrap.join_token,
                                });
                            if let Some(tok) = bootstrap.cluster_token {
                                req = req.header("x-cluster-token", tok);
                            }
                            let _ = req.send().await;
                        });

                        async move { (StatusCode::CREATED, Json(json!({ "id": pod_id }))) }
                    }),
                )
                .route(
                    "/pods/{pod_id}",
                    delete(move |Path(pod_id): Path<String>| {
                        let term = Arc::clone(&terminated_pods_h);
                        async move {
                            term.lock().await.push(pod_id);
                            StatusCode::NO_CONTENT
                        }
                    }),
                );
            let _ = axum::serve(runpod_listener, app).await;
        });

        // 3. Mock Control Plane serving deployment topology and tracking persisted worker_leases
        let persisted_leases: Arc<Mutex<Vec<PersistedWorkerLease>>> =
            Arc::new(Mutex::new(Vec::new()));
        let leases_get = Arc::clone(&persisted_leases);
        let leases_post = Arc::clone(&persisted_leases);
        let leases_del = Arc::clone(&persisted_leases);

        let cp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cp_addr = cp_listener.local_addr().unwrap();
        let cp_srv = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/internal/deployments/{model_id}",
                    get(move |Path(model_id): Path<String>| async move {
                        Json(ResolvedDeploymentTopology {
                            deployment: DeploymentRecord {
                                id: "dep-autoscale".to_string(),
                                model_id: model_id.clone(),
                                provider_id: "mac-pool".to_string(),
                                fallback_provider_ids: vec![
                                    "broken-cloud".to_string(),
                                    "runpod-burst".to_string(),
                                ],
                                instance_type: "NVIDIA RTX A6000".to_string(),
                                fallback_instance_types: vec![],
                                min_replicas: 0,
                                max_replicas: 2,
                                max_concurrent_per_worker: 1,
                                idle_timeout_sec: 1,
                                status: "ready".to_string(),
                            },
                            model: ModelRecord {
                                id: model_id,
                                display_name: "Qwen Scale".to_string(),
                                hf_repo: "Qwen/Qwen3".to_string(),
                                s3_uri: "s3://weights/qwen.gguf".to_string(),
                                format: "gguf".to_string(),
                                engine: EngineKind::LlamaServer,
                                vram_required_mb: 8192,
                                engine_config: ModelEngineConfig {
                                    context_length: 8192,
                                    tool_call_grammar: true,
                                    cache_reuse_tokens: 256,
                                    speculative_decoding: None,
                                    extra_args: vec![],
                                },
                            },
                            provider: ProviderRecord {
                                id: "mac-pool".to_string(),
                                name: "Standby Mac Pool".to_string(),
                                kind: ProviderKind::RemoteNode,
                                endpoint_url: None,
                                region: "local".to_string(),
                                credentials: None,
                                s3_endpoint_url: None,
                            },
                            fallback_providers: vec![
                                ProviderRecord {
                                    id: "broken-cloud".to_string(),
                                    name: "Broken Cloud".to_string(),
                                    kind: ProviderKind::Runpod,
                                    endpoint_url: Some(format!("http://{broken_addr}")),
                                    region: "us-east-1".to_string(),
                                    credentials: Some(ProviderRuntimeCredentials {
                                        api_key: Some("rp_broken".to_string()),
                                        ..Default::default()
                                    }),
                                    s3_endpoint_url: None,
                                },
                                ProviderRecord {
                                    id: "runpod-burst".to_string(),
                                    name: "RunPod Burst".to_string(),
                                    kind: ProviderKind::Runpod,
                                    endpoint_url: Some(format!("http://{runpod_addr}")),
                                    region: "eu-ro-1".to_string(),
                                    credentials: Some(ProviderRuntimeCredentials {
                                        api_key: Some("rp_valid".to_string()),
                                        s3_endpoint_url: Some(
                                            "https://acct.r2.cloudflarestorage.com".to_string(),
                                        ),
                                        s3_access_key_id: Some("r2-key".to_string()),
                                        s3_secret_access_key: Some("r2-sec".to_string()),
                                        ..Default::default()
                                    }),
                                    s3_endpoint_url: Some(
                                        "https://acct.r2.cloudflarestorage.com".to_string(),
                                    ),
                                },
                            ],
                            lora_adapters: vec![],
                        })
                    }),
                )
                .route(
                    "/internal/leases",
                    get(move || {
                        let l = Arc::clone(&leases_get);
                        async move {
                            let rows = l.lock().await.clone();
                            Json(json!({ "leases": rows }))
                        }
                    })
                    .post(move |Json(payload): Json<PersistedWorkerLease>| {
                        let l = Arc::clone(&leases_post);
                        async move {
                            let mut guard = l.lock().await;
                            guard.retain(|x| x.worker_id != payload.worker_id);
                            guard.push(payload);
                            (StatusCode::CREATED, Json(json!({ "ok": true })))
                        }
                    }),
                )
                .route(
                    "/internal/leases/{worker_id}",
                    delete(move |Path(worker_id): Path<String>| {
                        let l = Arc::clone(&leases_del);
                        async move {
                            l.lock().await.retain(|x| x.worker_id != worker_id);
                            Json(json!({ "workerId": worker_id, "deleted": true }))
                        }
                    }),
                );
            let _ = axum::serve(cp_listener, app).await;
        });

        // 4. Start Gateway worker control router
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let coord = ScaleToZeroCoordinator::new(
            format!("http://{cp_addr}"),
            "internal-sec".to_string(),
            format!("http://{gw_addr}"),
            "cluster-tok-scale".to_string(),
        );
        let gw_app = build_worker_control_router(Arc::clone(&coord));
        let gw_srv = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gw_app).await;
        });

        // PHASE A: No standby Mac connected -> fails over across mac-pool -> broken-cloud -> runpod-burst
        {
            let lease_a = coord.acquire_worker("qwen-scale", 11).await.unwrap();
            assert_eq!(lease_a.worker.provider_record.id, "runpod-burst");
            // A server error leaves open whether there is a pod, so the driver has asked again twice
            assert_eq!(broken_calls.load(Ordering::SeqCst), 3);
            assert_eq!(spawned_pods.load(Ordering::SeqCst), 1);
            only_lease(&persisted_leases).await;
        }
        // Wait for 1s idle timeout -> cloud pod is terminated and its persisted lease deleted
        for _ in 0..40 {
            if !coord.has_warm_worker("qwen-scale").await
                && persisted_leases.lock().await.is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!coord.has_warm_worker("qwen-scale").await);
        assert_eq!(
            terminated_pods.lock().await.as_slice(),
            &["pod_overflow_1".to_string()]
        );
        assert!(persisted_leases.lock().await.is_empty());

        // PHASE B: Connect 1 standby Mac -> prefers local standby first, then scales out 1 -> 2 to cloud on concurrency saturation
        let ws_url = format!("ws://{gw_addr}/internal/tunnel");
        let mut ws_req = ws_url.into_client_request().unwrap();
        ws_req.headers_mut().insert(
            "x-cluster-token",
            axum::http::HeaderValue::from_static("cluster-tok-scale"),
        );
        let tcp = TcpStream::connect(gw_addr).await.unwrap();
        let (ws_stream, _) = client_async(ws_req, tcp).await.unwrap();
        let (mut ws_sink, mut ws_rx) = ws_stream.split();

        let hello = serde_json::to_string(&NodeToGatewayFrame::StandbyHello {
            node_id: "mac-mini-m4".to_string(),
            hostname: "mac-mini.local".to_string(),
            vram_mb: 32768,
            peer_addr: None,
            rdma_device: None,
        })
        .unwrap();
        ws_sink.send(Message::Text(hello.into())).await.unwrap();

        let node_task = tokio::spawn(async move {
            while let Some(Ok(msg)) = ws_rx.next().await {
                if let Message::Text(txt) = msg
                    && let Ok(frame) = serde_json::from_str::<GatewayToNodeFrame>(&txt)
                {
                    match frame {
                        GatewayToNodeFrame::SpawnEngine {
                            request_id,
                            worker_id,
                            bootstrap,
                        } => {
                            // Verify S3 fallback metadata propagated from topology to credential-free remote-node!
                            assert_eq!(
                                bootstrap.s3_endpoint_url.as_deref(),
                                Some("https://acct.r2.cloudflarestorage.com")
                            );
                            assert_eq!(bootstrap.s3_access_key_id.as_deref(), Some("r2-key"));
                            let ready = serde_json::to_string(&NodeToGatewayFrame::EngineReady {
                                request_id,
                                worker_id,
                                model_id: bootstrap.model_id,
                            })
                            .unwrap();
                            let _ = ws_sink.send(Message::Text(ready.into())).await;
                        }
                        GatewayToNodeFrame::StopEngine {
                            request_id,
                            worker_id,
                        } => {
                            let stopped =
                                serde_json::to_string(&NodeToGatewayFrame::EngineStopped {
                                    request_id,
                                    worker_id,
                                })
                                .unwrap();
                            let _ = ws_sink.send(Message::Text(stopped.into())).await;
                        }
                        GatewayToNodeFrame::HttpRequest { stream_id, .. } => {
                            let head =
                                serde_json::to_string(&NodeToGatewayFrame::HttpResponseHead {
                                    stream_id: stream_id.clone(),
                                    status: 200,
                                    content_type: "application/json".to_string(),
                                    server: None,
                                })
                                .unwrap();
                            let chunk =
                                serde_json::to_string(&NodeToGatewayFrame::HttpResponseChunk {
                                    stream_id: stream_id.clone(),
                                    chunk_b64: base64::engine::general_purpose::STANDARD
                                        .encode(b"{}"),
                                })
                                .unwrap();
                            let end = serde_json::to_string(&NodeToGatewayFrame::HttpResponseEnd {
                                stream_id,
                                error: None,
                            })
                            .unwrap();
                            let _ = ws_sink.send(Message::Text(head.into())).await;
                            let _ = ws_sink.send(Message::Text(chunk.into())).await;
                            let _ = ws_sink.send(Message::Text(end.into())).await;
                        }
                        GatewayToNodeFrame::CancelHttpRequest { .. } => {}
                    }
                }
            }
        });

        for _ in 0..20 {
            if !coord.tunnels.standby_snapshot().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Request #1 wakes local standby Mac without spawning any new cloud pod!
        let lease_1 = coord.acquire_worker("qwen-scale", 100).await.unwrap();
        assert_eq!(
            lease_1.worker.provider_record.kind,
            ProviderKind::RemoteNode
        );
        assert!(lease_1.worker.inference_base_url.starts_with("tunnel://"));
        assert_eq!(spawned_pods.load(Ordering::SeqCst), 1); // unchanged from Phase A

        // Request #2 arrives while lease_1 is still in_flight (1 >= max_concurrent_per_worker=1):
        // immediately routes to warm worker without blocking AND triggers background 1 -> 2 burst to runpod-burst!
        let lease_2 = coord.acquire_worker("qwen-scale", 200).await.unwrap();
        assert_eq!(lease_2.worker.worker_id, lease_1.worker.worker_id);

        // Wait for background overflow replica #2 to finish registering, after the broken cloud's three calls
        for _ in 0..240 {
            if coord.fleet_snapshot().await.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(coord.fleet_snapshot().await.len(), 2);
        assert_eq!(spawned_pods.load(Ordering::SeqCst), 2); // pod_overflow_2 spawned!
        only_lease(&persisted_leases).await; // only cloud pod persisted to worker_leases

        // Request #3 lands directly on the unsaturated cloud overflow replica #2!
        let lease_3 = coord.acquire_worker("qwen-scale", 300).await.unwrap();
        assert_eq!(lease_3.worker.provider_record.id, "runpod-burst");
        assert!(lease_3.worker.inference_base_url.starts_with("http://"));

        // Request #4 arrives while BOTH replicas are saturated -> capped at maxReplicas=2 (no 3rd pod spawned!)
        let _lease_4 = coord.acquire_worker("qwen-scale", 400).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(spawned_pods.load(Ordering::SeqCst), 2);
        assert_eq!(coord.fleet_snapshot().await.len(), 2);

        drop(_lease_4);
        drop(lease_3);
        drop(lease_2);
        drop(lease_1);

        node_task.abort();
        gw_srv.abort();
        cp_srv.abort();
        runpod_srv.abort();
        cloud_wrk_srv.abort();
        broken_srv.abort();
    }

    #[tokio::test]
    async fn startup_reconciliation_readopts_healthy_http_leases_and_terminates_orphaned_cloud_pods()
     {
        use axum::routing::delete;
        use neargpu_protocol::{
            DeploymentRecord, ModelRecord, PersistedWorkerLease, ProviderKind, ProviderRecord,
            ProviderRuntimeCredentials, ResolvedDeploymentTopology,
        };
        use tokio::sync::Mutex;

        // 1. Live HTTP worker that survived Gateway restart
        let live_wrk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_wrk_addr = live_wrk_listener.local_addr().unwrap();
        let live_wrk_srv = tokio::spawn(async move {
            let app = Router::new().route("/health", get(|| async { StatusCode::OK }));
            let _ = axum::serve(live_wrk_listener, app).await;
        });

        // Obtain an unreachable port by binding and immediately dropping the listener
        let dead_port = {
            let tmp = TcpListener::bind("127.0.0.1:0").await.unwrap();
            tmp.local_addr().unwrap().port()
        };

        // 2. Mock RunPod API recording DELETE /pods/{id} termination calls
        let terminated_pods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let term_h = Arc::clone(&terminated_pods);
        let runpod_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runpod_addr = runpod_listener.local_addr().unwrap();
        let runpod_srv = tokio::spawn(async move {
            let app = Router::new().route(
                "/pods/{pod_id}",
                delete(move |Path(pod_id): Path<String>| {
                    let t = Arc::clone(&term_h);
                    async move {
                        t.lock().await.push(pod_id);
                        StatusCode::NO_CONTENT
                    }
                }),
            );
            let _ = axum::serve(runpod_listener, app).await;
        });

        let runpod_record = ProviderRecord {
            id: "runpod-reconcile".to_string(),
            name: "RunPod Reconcile".to_string(),
            kind: ProviderKind::Runpod,
            endpoint_url: Some(format!("http://{runpod_addr}")),
            region: "eu-ro-1".to_string(),
            credentials: Some(ProviderRuntimeCredentials {
                api_key: Some("rp_reconcile_secret".to_string()),
                ..Default::default()
            }),
            s3_endpoint_url: None,
        };

        // 3. Seed 3 persisted leases in mock Control Plane:
        //    - wrk-healthy-1: reachable /health -> should be re-adopted and kept
        //    - wrk-orphan-2: unreachable HTTP port -> should be terminated & lease deleted
        //    - wrk-stale-tunnel-3: tunnel:// from dead WS session -> should be terminated & lease deleted
        let leases_store: Arc<Mutex<Vec<PersistedWorkerLease>>> = Arc::new(Mutex::new(vec![
            PersistedWorkerLease {
                worker_id: "wrk-healthy-1".to_string(),
                deployment_id: Some("dep-rec".to_string()),
                model_id: "qwen-rec".to_string(),
                provider_id: "runpod-reconcile".to_string(),
                provider_instance_id: "pod_healthy_1".to_string(),
                inference_base_url: format!("http://{live_wrk_addr}"),
                join_token_hash: None,
                engine: None,
                idle_timeout_sec: 300,
                provider: Some(runpod_record.clone()),
            },
            PersistedWorkerLease {
                worker_id: "wrk-orphan-2".to_string(),
                deployment_id: Some("dep-rec".to_string()),
                model_id: "qwen-rec".to_string(),
                provider_id: "runpod-reconcile".to_string(),
                provider_instance_id: "pod_orphan_77".to_string(),
                inference_base_url: format!("http://127.0.0.1:{dead_port}"),
                join_token_hash: None,
                engine: None,
                idle_timeout_sec: 300,
                provider: Some(runpod_record.clone()),
            },
            PersistedWorkerLease {
                worker_id: "wrk-stale-tunnel-3".to_string(),
                deployment_id: Some("dep-rec".to_string()),
                model_id: "qwen-rec".to_string(),
                provider_id: "runpod-reconcile".to_string(),
                provider_instance_id: "pod_tunnel_88".to_string(),
                inference_base_url: "tunnel://wrk-stale-tunnel-3".to_string(),
                join_token_hash: None,
                engine: None,
                idle_timeout_sec: 300,
                provider: Some(runpod_record.clone()),
            },
        ]));

        let leases_get = Arc::clone(&leases_store);
        let leases_del = Arc::clone(&leases_store);
        let topo_prov = runpod_record.clone();

        let cp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cp_addr = cp_listener.local_addr().unwrap();
        let cp_srv = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/internal/deployments/{model_id}",
                    get(move |Path(model_id): Path<String>| {
                        let p = topo_prov.clone();
                        async move {
                            Json(ResolvedDeploymentTopology {
                                deployment: DeploymentRecord {
                                    id: "dep-rec".to_string(),
                                    model_id: model_id.clone(),
                                    provider_id: "runpod-reconcile".to_string(),
                                    fallback_provider_ids: vec![],
                                    instance_type: "NVIDIA RTX A6000".to_string(),
                                    fallback_instance_types: vec![],
                                    min_replicas: 0,
                                    max_replicas: 3,
                                    max_concurrent_per_worker: 2,
                                    idle_timeout_sec: 300,
                                    status: "ready".to_string(),
                                },
                                model: ModelRecord {
                                    id: model_id,
                                    display_name: "Qwen Rec".to_string(),
                                    hf_repo: "Qwen/Qwen3".to_string(),
                                    s3_uri: "s3://weights/qwen.gguf".to_string(),
                                    format: "gguf".to_string(),
                                    engine: EngineKind::LlamaServer,
                                    vram_required_mb: 8192,
                                    engine_config: ModelEngineConfig {
                                        context_length: 8192,
                                        tool_call_grammar: true,
                                        cache_reuse_tokens: 256,
                                        speculative_decoding: None,
                                        extra_args: vec![],
                                    },
                                },
                                provider: p,
                                fallback_providers: vec![],
                                lora_adapters: vec![],
                            })
                        }
                    }),
                )
                .route(
                    "/internal/leases",
                    get(move || {
                        let l = Arc::clone(&leases_get);
                        async move {
                            let rows = l.lock().await.clone();
                            Json(json!({ "leases": rows }))
                        }
                    }),
                )
                .route(
                    "/internal/leases/{worker_id}",
                    delete(move |Path(worker_id): Path<String>| {
                        let l = Arc::clone(&leases_del);
                        async move {
                            l.lock().await.retain(|x| x.worker_id != worker_id);
                            Json(json!({ "workerId": worker_id, "deleted": true }))
                        }
                    }),
                );
            let _ = axum::serve(cp_listener, app).await;
        });

        let coord = ScaleToZeroCoordinator::new(
            format!("http://{cp_addr}"),
            "internal-sec".to_string(),
            "http://127.0.0.1:8081".to_string(),
            "cluster-token".to_string(),
        );

        // Wait deterministically for startup reconciliation (idempotent via reconcile_lock)
        let _ = coord.reconcile_persisted_leases().await.unwrap();

        let fleet = coord.fleet_snapshot().await;
        assert_eq!(fleet.len(), 1);
        assert_eq!(fleet[0].worker_id, "wrk-healthy-1");
        assert_eq!(fleet[0].max_concurrent, 2);

        assert_eq!(only_lease(&leases_store).await.worker_id, "wrk-healthy-1");
        let mut term = terminated_pods.lock().await.clone();
        term.sort();
        assert_eq!(
            term,
            vec!["pod_orphan_77".to_string(), "pod_tunnel_88".to_string()]
        );

        cp_srv.abort();
        runpod_srv.abort();
        live_wrk_srv.abort();
    }

    #[tokio::test]
    async fn explicit_provider_targeting_isolates_worker_pools_enforces_precedence_and_expands_models_list()
     {
        use axum::extract::Query;
        use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
        use futures_util::{SinkExt, StreamExt};
        use neargpu_protocol::{
            DeploymentRecord, GatewayToNodeFrame, ModelRecord, NodeToGatewayFrame, ProviderKind,
            ProviderRecord, ProviderRuntimeCredentials, ResolvedDeploymentTopology,
        };
        use serde::Deserialize;
        use serde_json::Value;
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpStream;
        use tokio_tungstenite::{
            client_async,
            tungstenite::{Message, client::IntoClientRequest},
        };

        #[derive(Deserialize)]
        struct ProviderQuery {
            #[serde(rename = "providerId")]
            provider_id: Option<String>,
        }

        // 1. Simulated cloud worker HTTP server + mock RunPod REST API
        let cloud_wrk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cloud_wrk_addr = cloud_wrk_listener.local_addr().unwrap();
        let cloud_wrk_srv = tokio::spawn(async move {
            let app = Router::new()
                .route("/health", get(|| async { StatusCode::OK }))
                .route(
                    "/v1/chat/completions",
                    post(|Json(req): Json<Value>| async move {
                        assert_eq!(req.get("model").and_then(Value::as_str), Some("qwen-coder"));
                        Json(json!({
                            "choices": [{ "message": { "role": "assistant", "content": "RUNPOD_CLOUD_REPLY" } }],
                            "usage": { "prompt_tokens": 12, "completion_tokens": 4 }
                        }))
                    }),
                );
            let _ = axum::serve(cloud_wrk_listener, app).await;
        });

        let spawned_cloud_pods = Arc::new(AtomicUsize::new(0));
        let spawned_cloud_h = Arc::clone(&spawned_cloud_pods);
        let runpod_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runpod_addr = runpod_listener.local_addr().unwrap();
        let runpod_srv = tokio::spawn(async move {
            let app = Router::new().route(
                "/pods",
                post(move |Json(payload): Json<Value>| {
                    let count = spawned_cloud_h.fetch_add(1, Ordering::SeqCst) + 1;
                    let pod_id = format!("pod_target_{count}");
                    let pod_id_reg = pod_id.clone();
                    let bootstrap_str = payload["env"]["WORKER_BOOTSTRAP_JSON"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    let bootstrap: WorkerBootstrapPayload =
                        serde_json::from_str(&bootstrap_str).unwrap();
                    let worker_base = format!("http://{cloud_wrk_addr}");

                    tokio::spawn(async move {
                        let mut req = reqwest::Client::new()
                            .post(format!(
                                "{}/internal/nodes/register",
                                bootstrap.gateway_control_url
                            ))
                            .json(&NodeRegistrationRequest {
                                worker_id: format!("wrk-target-cloud-{count}"),
                                provider_instance_id: pod_id_reg,
                                deployment_id: bootstrap.deployment_id,
                                model_id: bootstrap.model_id,
                                inference_base_url: worker_base,
                                join_token: bootstrap.join_token,
                            });
                        if let Some(tok) = bootstrap.cluster_token {
                            req = req.header("x-cluster-token", tok);
                        }
                        let _ = req.send().await;
                    });

                    async move { (StatusCode::CREATED, Json(json!({ "id": pod_id }))) }
                }),
            );
            let _ = axum::serve(runpod_listener, app).await;
        });

        let mac_studio_prov = ProviderRecord {
            id: "mac-studio".to_string(),
            name: "Mac Studio".to_string(),
            kind: ProviderKind::RemoteNode,
            endpoint_url: Some("node://mac-studio".to_string()),
            region: "lan".to_string(),
            credentials: None,
            s3_endpoint_url: None,
        };
        let mac_mini_prov = ProviderRecord {
            id: "mac-mini".to_string(),
            name: "Mac Mini".to_string(),
            kind: ProviderKind::RemoteNode,
            endpoint_url: Some("node://mac-mini".to_string()),
            region: "lan".to_string(),
            credentials: None,
            s3_endpoint_url: None,
        };
        let runpod_prov = ProviderRecord {
            id: "runpod-cloud".to_string(),
            name: "RunPod Cloud".to_string(),
            kind: ProviderKind::Runpod,
            endpoint_url: Some(format!("http://{runpod_addr}")),
            region: "eu-ro-1".to_string(),
            credentials: Some(ProviderRuntimeCredentials {
                api_key: Some("rp_target_key".to_string()),
                ..Default::default()
            }),
            s3_endpoint_url: None,
        };

        let mut provider_map = HashMap::new();
        provider_map.insert("mac-studio".to_string(), mac_studio_prov.clone());
        provider_map.insert("mac-mini".to_string(), mac_mini_prov.clone());
        provider_map.insert("runpod-cloud".to_string(), runpod_prov.clone());
        let provider_map = Arc::new(provider_map);
        let provider_map_cp = Arc::clone(&provider_map);

        // 2. Mock Control Plane supporting /api/v1/models, /api/v1/deployments, /internal/verify-key, and ?providerId=
        let cp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cp_addr = cp_listener.local_addr().unwrap();
        let cp_srv = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/api/v1/models",
                    get(|| async {
                        Json(json!({
                            "models": [{ "id": "qwen-coder" }]
                        }))
                    }),
                )
                .route(
                    "/api/v1/deployments",
                    get(|| async {
                        Json(json!({
                            "deployments": [{
                                "id": "dep-hybrid-qwen",
                                "modelId": "qwen-coder",
                                "providerId": "mac-studio",
                                "fallbackProviderIds": ["mac-mini", "runpod-cloud"]
                            }]
                        }))
                    }),
                )
                .route(
                    "/internal/verify-key",
                    post(|Json(body): Json<Value>| async move {
                        match body.get("token").and_then(Value::as_str) {
                            Some("ngpu_sk_unpinned") => Json(json!({
                                "valid": true,
                                "keyId": "k-unpinned",
                                "allowedModels": ["qwen-coder"],
                                "providerId": null
                            })),
                            Some("ngpu_sk_pinned_cloud") => Json(json!({
                                "valid": true,
                                "keyId": "k-pinned-cloud",
                                "allowedModels": ["qwen-coder"],
                                "providerId": "runpod-cloud"
                            })),
                            Some("ngpu_sk_strict_mac_only") => Json(json!({
                                "valid": true,
                                "keyId": "k-strict-mac",
                                "allowedModels": ["qwen-coder@mac-studio"],
                                "providerId": null
                            })),
                            _ => Json(json!({ "valid": false })),
                        }
                    }),
                )
                .route(
                    "/internal/deployments/{model_id}",
                    get(
                        move |Path(model_id): Path<String>, Query(q): Query<ProviderQuery>| {
                            let pmap = Arc::clone(&provider_map_cp);
                            async move {
                                if model_id != "qwen-coder" {
                                    return StatusCode::NOT_FOUND.into_response();
                                }
                                let (primary, fallbacks) = match q.provider_id.as_deref() {
                                    Some(pid) => {
                                        let Some(p) = pmap.get(pid).cloned() else {
                                            return StatusCode::NOT_FOUND.into_response();
                                        };
                                        (p, vec![])
                                    }
                                    None => (
                                        pmap.get("mac-studio").unwrap().clone(),
                                        vec![
                                            pmap.get("mac-mini").unwrap().clone(),
                                            pmap.get("runpod-cloud").unwrap().clone(),
                                        ],
                                    ),
                                };
                                Json(ResolvedDeploymentTopology {
                                    deployment: DeploymentRecord {
                                        id: "dep-hybrid-qwen".to_string(),
                                        model_id: model_id.clone(),
                                        provider_id: "mac-studio".to_string(),
                                        fallback_provider_ids: vec![
                                            "mac-mini".to_string(),
                                            "runpod-cloud".to_string(),
                                        ],
                                        instance_type: "NVIDIA RTX A6000".to_string(),
                                        fallback_instance_types: vec![],
                                        min_replicas: 0,
                                        max_replicas: 3,
                                        max_concurrent_per_worker: 4,
                                        idle_timeout_sec: 60,
                                        status: "ready".to_string(),
                                    },
                                    model: ModelRecord {
                                        id: model_id,
                                        display_name: "Qwen Coder".to_string(),
                                        hf_repo: "Qwen/Qwen3".to_string(),
                                        s3_uri: "s3://weights/qwen.gguf".to_string(),
                                        format: "gguf".to_string(),
                                        engine: EngineKind::LlamaServer,
                                        vram_required_mb: 4096,
                                        engine_config: ModelEngineConfig {
                                            context_length: 8192,
                                            tool_call_grammar: true,
                                            cache_reuse_tokens: 256,
                                            speculative_decoding: None,
                                            extra_args: vec![],
                                        },
                                    },
                                    provider: primary,
                                    fallback_providers: fallbacks,
                                    lora_adapters: vec![],
                                })
                                .into_response()
                            }
                        },
                    ),
                )
                .route(
                    "/internal/leases",
                    get(|| async { Json(json!({ "leases": [] })) })
                        .post(|| async { (StatusCode::CREATED, Json(json!({ "ok": true }))) }),
                )
                .route(
                    "/internal/usage",
                    post(|| async { (StatusCode::CREATED, Json(json!({ "id": "u-1" }))) }),
                );
            let _ = axum::serve(cp_listener, app).await;
        });

        // 3. Start Gateway public + internal worker router
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let cp_url = format!("http://{cp_addr}");
        let coord = ScaleToZeroCoordinator::new(
            cp_url.clone(),
            "sec".to_string(),
            format!("http://{gw_addr}"),
            "cluster-tok-target".to_string(),
        );
        let pub_state = PublicGatewayState {
            auth: Arc::new(AuthVerifier::new(cp_url.clone(), "sec".to_string())),
            coordinator: Arc::clone(&coord),
            http: reqwest::Client::new(),
            control_plane_url: cp_url,
            internal_secret: "sec".to_string(),
        };
        let gw_app = Router::new()
            .route("/v1/models", get(handle_list_models))
            .route("/v1/chat/completions", post(handle_chat_completions))
            .with_state(pub_state)
            .merge(build_worker_control_router(Arc::clone(&coord)));
        let gw_srv = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gw_app).await;
        });

        // 4. Connect TWO distinct standby Macs (`mac-studio` and `mac-mini`) via /internal/tunnel
        async fn spawn_mock_standby_mac(
            gw_addr: std::net::SocketAddr,
            node_id: &'static str,
            marker_reply: &'static str,
        ) -> tokio::task::JoinHandle<()> {
            let ws_url = format!("ws://{gw_addr}/internal/tunnel");
            let mut ws_req = ws_url.into_client_request().unwrap();
            ws_req.headers_mut().insert(
                "x-cluster-token",
                axum::http::HeaderValue::from_static("cluster-tok-target"),
            );
            let tcp = TcpStream::connect(gw_addr).await.unwrap();
            let (ws_stream, _) = client_async(ws_req, tcp).await.unwrap();
            let (mut ws_sink, mut ws_rx) = ws_stream.split();

            let hello = serde_json::to_string(&NodeToGatewayFrame::StandbyHello {
                node_id: node_id.to_string(),
                hostname: format!("{node_id}.local"),
                vram_mb: 32768,
                peer_addr: None,
                rdma_device: None,
            })
            .unwrap();
            ws_sink.send(Message::Text(hello.into())).await.unwrap();

            tokio::spawn(async move {
                while let Some(Ok(msg)) = ws_rx.next().await {
                    if let Message::Text(txt) = msg
                        && let Ok(frame) = serde_json::from_str::<GatewayToNodeFrame>(&txt)
                    {
                        match frame {
                            GatewayToNodeFrame::SpawnEngine {
                                request_id,
                                worker_id,
                                bootstrap,
                            } => {
                                let ready =
                                    serde_json::to_string(&NodeToGatewayFrame::EngineReady {
                                        request_id,
                                        worker_id,
                                        model_id: bootstrap.model_id,
                                    })
                                    .unwrap();
                                let _ = ws_sink.send(Message::Text(ready.into())).await;
                            }
                            GatewayToNodeFrame::HttpRequest {
                                stream_id,
                                body_b64,
                                ..
                            } => {
                                let decoded = BASE64.decode(body_b64.as_bytes()).unwrap();
                                let req_json: Value = serde_json::from_slice(&decoded).unwrap();
                                // Gateway MUST strip `@<provider>` before forwarding upstream!
                                assert_eq!(
                                    req_json.get("model").and_then(Value::as_str),
                                    Some("qwen-coder")
                                );

                                let head =
                                    serde_json::to_string(&NodeToGatewayFrame::HttpResponseHead {
                                        stream_id: stream_id.clone(),
                                        status: 200,
                                        content_type: "application/json".to_string(),
                                        server: None,
                                    })
                                    .unwrap();
                                let body_bytes = serde_json::to_vec(&json!({
                                    "choices": [{ "message": { "role": "assistant", "content": marker_reply } }],
                                    "usage": { "prompt_tokens": 9, "completion_tokens": 3 }
                                }))
                                .unwrap();
                                let chunk =
                                    serde_json::to_string(&NodeToGatewayFrame::HttpResponseChunk {
                                        stream_id: stream_id.clone(),
                                        chunk_b64: BASE64.encode(&body_bytes),
                                    })
                                    .unwrap();
                                let end =
                                    serde_json::to_string(&NodeToGatewayFrame::HttpResponseEnd {
                                        stream_id,
                                        error: None,
                                    })
                                    .unwrap();
                                let _ = ws_sink.send(Message::Text(head.into())).await;
                                let _ = ws_sink.send(Message::Text(chunk.into())).await;
                                let _ = ws_sink.send(Message::Text(end.into())).await;
                            }
                            GatewayToNodeFrame::StopEngine {
                                request_id,
                                worker_id,
                            } => {
                                let stopped =
                                    serde_json::to_string(&NodeToGatewayFrame::EngineStopped {
                                        request_id,
                                        worker_id,
                                    })
                                    .unwrap();
                                let _ = ws_sink.send(Message::Text(stopped.into())).await;
                            }
                            GatewayToNodeFrame::CancelHttpRequest { .. } => {}
                        }
                    }
                }
            })
        }

        let mac_mini_task = spawn_mock_standby_mac(gw_addr, "mac-mini", "MAC_MINI_REPLY").await;
        let mac_studio_task =
            spawn_mock_standby_mac(gw_addr, "mac-studio", "MAC_STUDIO_REPLY").await;

        for _ in 0..30 {
            if coord.tunnels.standby_snapshot().await.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(coord.tunnels.standby_snapshot().await.len(), 2);

        let client = reqwest::Client::new();

        // 5. Verify GET /v1/models lists base + provider-qualified targets filtered by key permissions
        let models_all: Value = client
            .get(format!("http://{gw_addr}/v1/models"))
            .header("authorization", "Bearer ngpu_sk_unpinned")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let all_ids: Vec<&str> = models_all["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(
            all_ids,
            vec![
                "qwen-coder",
                "qwen-coder@mac-studio",
                "qwen-coder@mac-mini",
                "qwen-coder@runpod-cloud"
            ]
        );

        let models_strict: Value = client
            .get(format!("http://{gw_addr}/v1/models"))
            .header("authorization", "Bearer ngpu_sk_strict_mac_only")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let strict_ids: Vec<&str> = models_strict["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(strict_ids, vec!["qwen-coder@mac-studio"]);

        // 6. Enforce 400 on malformed selector and 403 on unauthorized model@provider target
        let bad_sel_res = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_unpinned")
            .json(&json!({ "model": "qwen-coder@", "messages": [] }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_sel_res.status(), reqwest::StatusCode::BAD_REQUEST);

        let forbidden_res = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_strict_mac_only")
            .json(&json!({ "model": "qwen-coder@runpod-cloud", "messages": [] }))
            .send()
            .await
            .unwrap();
        assert_eq!(forbidden_res.status(), reqwest::StatusCode::FORBIDDEN);
        assert_eq!(spawned_cloud_pods.load(Ordering::SeqCst), 0);

        // 7. Key pinned to `runpod-cloud` sending bare `qwen-coder` spawns and routes to cloud pod
        let pinned_cloud_res: Value = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_pinned_cloud")
            .json(&json!({
                "model": "qwen-coder",
                "messages": [{ "role": "user", "content": "Hi cloud" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            pinned_cloud_res["choices"][0]["message"]["content"].as_str(),
            Some("RUNPOD_CLOUD_REPLY")
        );
        assert_eq!(spawned_cloud_pods.load(Ordering::SeqCst), 1);

        // 8. Even with `runpod-cloud` warm, explicit `qwen-coder@mac-studio` and `qwen-coder@mac-mini`
        //    isolate their worker pools and claim the exact `node://<nodeId>` standby Macs!
        let studio_res: Value = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_unpinned")
            .json(&json!({
                "model": "qwen-coder@mac-studio",
                "messages": [{ "role": "user", "content": "Hi studio" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            studio_res["choices"][0]["message"]["content"].as_str(),
            Some("MAC_STUDIO_REPLY")
        );

        let mini_res: Value = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_unpinned")
            .json(&json!({
                "model": "qwen-coder@mac-mini",
                "messages": [{ "role": "user", "content": "Hi mini" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            mini_res["choices"][0]["message"]["content"].as_str(),
            Some("MAC_MINI_REPLY")
        );

        // 9. Precedence: `x-ngpu-provider` overrides key pin, and inline `model@provider` overrides both
        let hdr_override_res: Value = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_pinned_cloud")
            .header("x-ngpu-provider", "mac-studio")
            .json(&json!({
                "model": "qwen-coder",
                "messages": [{ "role": "user", "content": "Header override" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            hdr_override_res["choices"][0]["message"]["content"].as_str(),
            Some("MAC_STUDIO_REPLY")
        );

        let inline_override_res: Value = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_pinned_cloud")
            .header("x-ngpu-provider", "mac-studio")
            .json(&json!({
                "model": "qwen-coder@mac-mini",
                "messages": [{ "role": "user", "content": "Inline override" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            inline_override_res["choices"][0]["message"]["content"].as_str(),
            Some("MAC_MINI_REPLY")
        );

        mac_studio_task.abort();
        mac_mini_task.abort();
        gw_srv.abort();
        cp_srv.abort();
        runpod_srv.abort();
        cloud_wrk_srv.abort();
    }

    #[tokio::test]
    async fn multi_node_gang_pooling_transport_negotiation_failover_and_disconnect_fencing() {
        use axum::{
            Json,
            extract::{Path, Query},
            http::StatusCode,
            response::IntoResponse,
            routing::{delete, get, post},
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
        use futures_util::{SinkExt, StreamExt};
        use neargpu_protocol::{
            DeploymentRecord, GangBootstrapConfig, GangTransport, GatewayToNodeFrame, ModelRecord,
            NodeToGatewayFrame, ProviderKind, ProviderRecord, ProviderRuntimeCredentials,
            ResolvedDeploymentTopology,
        };
        use serde::Deserialize;
        use serde_json::{Value, json};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpStream;
        use tokio::sync::Mutex;
        use tokio_tungstenite::{
            client_async,
            tungstenite::{Message, client::IntoClientRequest},
        };

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct GangProviderQuery {
            provider_id: Option<String>,
        }

        // 1. Mock cloud worker HTTP endpoint for partial-gang failover
        let cloud_wrk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cloud_wrk_addr = cloud_wrk_listener.local_addr().unwrap();
        let cloud_wrk_app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{ "message": { "role": "assistant", "content": "CLOUD_FALLBACK_OK" } }],
                    "usage": { "prompt_tokens": 11, "completion_tokens": 4 }
                }))
            }),
        );
        let cloud_wrk_srv = tokio::spawn(async move {
            let _ = axum::serve(cloud_wrk_listener, cloud_wrk_app).await;
        });

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_url = format!("http://{gw_addr}");

        // 2. Mock RunPod REST v1 server (`POST /pods` + `DELETE /pods/{id}`) for `cloud-backup`
        let runpod_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runpod_addr = runpod_listener.local_addr().unwrap();
        let runpod_app = Router::new()
            .route(
                "/pods",
                post(move |Json(payload): Json<Value>| async move {
                    let pod_id = "pod_gang_fallback_1".to_string();
                    let pod_id_reg = pod_id.clone();
                    let bootstrap_str = payload["env"]["WORKER_BOOTSTRAP_JSON"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    let bootstrap: WorkerBootstrapPayload =
                        serde_json::from_str(&bootstrap_str).unwrap();
                    let worker_base = format!("http://{cloud_wrk_addr}");

                    tokio::spawn(async move {
                        let mut req = reqwest::Client::new()
                            .post(format!(
                                "{}/internal/nodes/register",
                                bootstrap.gateway_control_url
                            ))
                            .json(&NodeRegistrationRequest {
                                worker_id: "wrk-cloud-fallback-1".to_string(),
                                provider_instance_id: pod_id_reg,
                                deployment_id: bootstrap.deployment_id,
                                model_id: bootstrap.model_id,
                                inference_base_url: worker_base,
                                join_token: bootstrap.join_token,
                            });
                        if let Some(tok) = bootstrap.cluster_token {
                            req = req.header("x-cluster-token", tok);
                        }
                        let _ = req.send().await;
                    });

                    (StatusCode::CREATED, Json(json!({ "id": pod_id })))
                }),
            )
            .route(
                "/pods/{pod_id}",
                delete(|| async { StatusCode::NO_CONTENT }),
            );
        let runpod_srv = tokio::spawn(async move {
            let _ = axum::serve(runpod_listener, runpod_app).await;
        });

        // 3. Mock Control Plane serving a 48 GiB (`49152` MiB) MLX model backed by `gang://mac-0,mac-1?transport=auto`
        //    with `cloud-backup` as fallbackProvider
        let cp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cp_addr = cp_listener.local_addr().unwrap();
        let cp_url = format!("http://{cp_addr}");

        let gang_prov = ProviderRecord {
            id: "tb-gang".to_string(),
            name: "Thunderbolt 2-Mac Gang".to_string(),
            kind: ProviderKind::RemoteNode,
            endpoint_url: Some("gang://mac-0,mac-1?transport=auto".to_string()),
            region: "office-lan".to_string(),
            credentials: None,
            s3_endpoint_url: None,
        };
        let cloud_prov = ProviderRecord {
            id: "cloud-backup".to_string(),
            name: "Cloud Backup".to_string(),
            kind: ProviderKind::Runpod,
            endpoint_url: Some(format!("http://{runpod_addr}")),
            region: "SECURE".to_string(),
            credentials: Some(ProviderRuntimeCredentials {
                api_key: Some("rp_test".to_string()),
                s3_endpoint_url: Some("https://acct.r2.cloudflarestorage.com".to_string()),
                s3_region: Some("auto".to_string()),
                s3_access_key_id: Some("r2-key".to_string()),
                s3_secret_access_key: Some("r2-sec".to_string()),
                ..Default::default()
            }),
            s3_endpoint_url: None,
        };

        let cp_app = Router::new()
            .route(
                "/internal/verify-key",
                post(|| async {
                    Json(json!({
                        "valid": true,
                        "keyId": "key-gang-e2e",
                        "allowedModels": ["qwen-gang-72b"],
                        "providerId": null
                    }))
                }),
            )
            .route(
                "/internal/deployments/{model_id}",
                get(
                    move |Path(model_id): Path<String>, Query(q): Query<GangProviderQuery>| {
                        let gang_p = gang_prov.clone();
                        let cloud_p = cloud_prov.clone();
                        async move {
                            if model_id != "qwen-gang-72b" {
                                return StatusCode::NOT_FOUND.into_response();
                            }
                            let (primary, fallbacks) = match q.provider_id.as_deref() {
                                Some("tb-gang") => (gang_p, vec![]),
                                Some("cloud-backup") => (cloud_p, vec![]),
                                Some(_) => return StatusCode::NOT_FOUND.into_response(),
                                None => (gang_p, vec![cloud_p]),
                            };

                            Json(ResolvedDeploymentTopology {
                                deployment: DeploymentRecord {
                                    id: "dep-qwen-gang-72b".to_string(),
                                    model_id: model_id.clone(),
                                    provider_id: "tb-gang".to_string(),
                                    fallback_provider_ids: vec!["cloud-backup".to_string()],
                                    instance_type: "Apple Silicon Gang".to_string(),
                                    fallback_instance_types: vec![],
                                    min_replicas: 0,
                                    max_replicas: 1,
                                    max_concurrent_per_worker: 4,
                                    idle_timeout_sec: 1,
                                    status: "ready".to_string(),
                                },
                                model: ModelRecord {
                                    id: model_id,
                                    display_name: "Qwen 72B MLX Gang".to_string(),
                                    hf_repo: "mlx-community/Qwen2.5-Coder-72B-4bit".to_string(),
                                    s3_uri: "s3://weights/qwen-72b-mlx-4bit".to_string(),
                                    format: "safetensors".to_string(),
                                    engine: EngineKind::Mlx,
                                    vram_required_mb: 49152,
                                    engine_config: ModelEngineConfig {
                                        context_length: 32768,
                                        tool_call_grammar: true,
                                        cache_reuse_tokens: 256,
                                        speculative_decoding: None,
                                        extra_args: vec![],
                                    },
                                },
                                provider: primary,
                                fallback_providers: fallbacks,
                                lora_adapters: vec![],
                            })
                            .into_response()
                        }
                    },
                ),
            )
            .route(
                "/internal/leases",
                get(|| async { Json(json!({ "leases": [] })) })
                    .post(|| async { (StatusCode::CREATED, Json(json!({ "ok": true }))) }),
            )
            .route(
                "/internal/leases/{worker_id}",
                delete(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/internal/usage",
                post(|| async { (StatusCode::CREATED, Json(json!({ "id": "u-gang-1" }))) }),
            );
        let cp_srv = tokio::spawn(async move {
            let _ = axum::serve(cp_listener, cp_app).await;
        });

        // 4. Start Gateway (`ScaleToZeroCoordinator::new` automatically starts the 1s idle reaper)
        let coord = ScaleToZeroCoordinator::new(
            cp_url.clone(),
            "sec".to_string(),
            gw_url.clone(),
            "cluster-tok-gang".to_string(),
        );
        let pub_state = PublicGatewayState {
            auth: Arc::new(AuthVerifier::new(cp_url.clone(), "sec".to_string())),
            coordinator: Arc::clone(&coord),
            http: reqwest::Client::new(),
            control_plane_url: cp_url,
            internal_secret: "sec".to_string(),
        };
        let gw_app = Router::new()
            .route("/v1/chat/completions", post(handle_chat_completions))
            .with_state(pub_state)
            .merge(build_worker_control_router(Arc::clone(&coord)));
        let gw_srv = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gw_app).await;
        });

        struct MockGangMemberObs {
            spawns: Mutex<Vec<GangBootstrapConfig>>,
            stops: AtomicUsize,
            http_requests: AtomicUsize,
        }

        async fn connect_mock_gang_mac(
            gw_addr: std::net::SocketAddr,
            node_id: &'static str,
            vram_mb: u32,
            peer_addr: Option<&'static str>,
            rdma_device: Option<&'static str>,
        ) -> (tokio::task::JoinHandle<()>, Arc<MockGangMemberObs>) {
            let ws_url = format!("ws://{gw_addr}/internal/tunnel");
            let mut ws_req = ws_url.into_client_request().unwrap();
            ws_req.headers_mut().insert(
                "x-cluster-token",
                axum::http::HeaderValue::from_static("cluster-tok-gang"),
            );
            let tcp = TcpStream::connect(gw_addr).await.unwrap();
            let (ws_stream, _) = client_async(ws_req, tcp).await.unwrap();
            let (mut ws_sink, mut ws_rx) = ws_stream.split();

            let hello = serde_json::to_string(&NodeToGatewayFrame::StandbyHello {
                node_id: node_id.to_string(),
                hostname: format!("{node_id}.local"),
                vram_mb,
                peer_addr: peer_addr.map(ToString::to_string),
                rdma_device: rdma_device.map(ToString::to_string),
            })
            .unwrap();
            ws_sink.send(Message::Text(hello.into())).await.unwrap();

            let obs = Arc::new(MockGangMemberObs {
                spawns: Mutex::new(Vec::new()),
                stops: AtomicUsize::new(0),
                http_requests: AtomicUsize::new(0),
            });
            let obs_for_task = Arc::clone(&obs);

            let task = tokio::spawn(async move {
                let mut current_transport = "UNKNOWN";
                while let Some(Ok(msg)) = ws_rx.next().await {
                    if let Message::Text(txt) = msg
                        && let Ok(frame) = serde_json::from_str::<GatewayToNodeFrame>(&txt)
                    {
                        match frame {
                            GatewayToNodeFrame::SpawnEngine {
                                request_id,
                                worker_id,
                                bootstrap,
                            } => {
                                if let Some(ref gang) = bootstrap.gang {
                                    current_transport = match gang.transport {
                                        GangTransport::Jaccl => "JACCL",
                                        GangTransport::Ring => "RING",
                                    };
                                    obs_for_task.spawns.lock().await.push(gang.clone());
                                }
                                let ready =
                                    serde_json::to_string(&NodeToGatewayFrame::EngineReady {
                                        request_id,
                                        worker_id,
                                        model_id: bootstrap.model_id,
                                    })
                                    .unwrap();
                                let _ = ws_sink.send(Message::Text(ready.into())).await;
                            }
                            GatewayToNodeFrame::HttpRequest { stream_id, .. } => {
                                obs_for_task.http_requests.fetch_add(1, Ordering::SeqCst);
                                let head =
                                    serde_json::to_string(&NodeToGatewayFrame::HttpResponseHead {
                                        stream_id: stream_id.clone(),
                                        status: 200,
                                        content_type: "application/json".to_string(),
                                        server: None,
                                    })
                                    .unwrap();
                                let reply_text = format!("GANG_{current_transport}_{node_id}_OK");
                                let body_bytes = serde_json::to_vec(&json!({
                                    "choices": [{ "message": { "role": "assistant", "content": reply_text } }],
                                    "usage": { "prompt_tokens": 12, "completion_tokens": 5 }
                                }))
                                .unwrap();
                                let chunk =
                                    serde_json::to_string(&NodeToGatewayFrame::HttpResponseChunk {
                                        stream_id: stream_id.clone(),
                                        chunk_b64: BASE64.encode(&body_bytes),
                                    })
                                    .unwrap();
                                let end =
                                    serde_json::to_string(&NodeToGatewayFrame::HttpResponseEnd {
                                        stream_id,
                                        error: None,
                                    })
                                    .unwrap();
                                let _ = ws_sink.send(Message::Text(head.into())).await;
                                let _ = ws_sink.send(Message::Text(chunk.into())).await;
                                let _ = ws_sink.send(Message::Text(end.into())).await;
                            }
                            GatewayToNodeFrame::StopEngine {
                                request_id,
                                worker_id,
                            } => {
                                obs_for_task.stops.fetch_add(1, Ordering::SeqCst);
                                let stopped =
                                    serde_json::to_string(&NodeToGatewayFrame::EngineStopped {
                                        request_id,
                                        worker_id,
                                    })
                                    .unwrap();
                                let _ = ws_sink.send(Message::Text(stopped.into())).await;
                            }
                            GatewayToNodeFrame::CancelHttpRequest { .. } => {}
                        }
                    }
                }
            });

            (task, obs)
        }

        let client = reqwest::Client::new();

        // PHASE 1: Only `mac-0` (32 GiB) is connected -> gang is incomplete, `mac-0` stays idle,
        //          and Gateway fails over cleanly to `cloud-backup`!
        let (mac0_task, mac0_obs) = connect_mock_gang_mac(
            gw_addr,
            "mac-0",
            32768,
            Some("169.254.10.1"),
            Some("rdma_en2"),
        )
        .await;

        for _ in 0..30 {
            if coord.tunnels.standby_snapshot().await.len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(coord.tunnels.standby_snapshot().await.len(), 1);

        let fallback_res: Value = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_gang_test")
            .json(&json!({
                "model": "qwen-gang-72b",
                "messages": [{ "role": "user", "content": "Partial gang should fail over" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            fallback_res["choices"][0]["message"]["content"].as_str(),
            Some("CLOUD_FALLBACK_OK")
        );
        assert!(
            mac0_obs.spawns.lock().await.is_empty(),
            "surviving Mac must not receive SpawnEngine when gang member is missing"
        );
        let snap_after_partial = coord.tunnels.standby_snapshot().await;
        assert!(!snap_after_partial[0].busy);

        // Wait for the temporary cloud worker (`idleTimeoutSec: 1`) to scale back to 0
        for _ in 0..35 {
            if !coord.has_warm_worker("qwen-gang-72b").await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!coord.has_warm_worker("qwen-gang-72b").await);

        // PHASE 2: Connect `mac-1` (32 GiB, TB5 RDMA `rdma_en3`) -> 32 + 32 = 64 GiB >= 48 GiB!
        //          Auto transport selects `Jaccl`, wakes Rank 0 + Rank 1, routes HTTP solely to Rank 0.
        let (mac1_task, mac1_obs) = connect_mock_gang_mac(
            gw_addr,
            "mac-1",
            32768,
            Some("169.254.10.2"),
            Some("rdma_en3"),
        )
        .await;

        for _ in 0..30 {
            if coord.tunnels.standby_snapshot().await.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let jaccl_res: Value = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_gang_test")
            .json(&json!({
                "model": "qwen-gang-72b",
                "messages": [{ "role": "user", "content": "Wake full TB5 RDMA gang" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            jaccl_res["choices"][0]["message"]["content"].as_str(),
            Some("GANG_JACCL_mac-0_OK")
        );
        assert_eq!(mac0_obs.http_requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            mac1_obs.http_requests.load(Ordering::SeqCst),
            0,
            "follower Rank 1 must never receive HTTP requests"
        );

        {
            let m0_spawns = mac0_obs.spawns.lock().await;
            let m1_spawns = mac1_obs.spawns.lock().await;
            assert_eq!(m0_spawns.len(), 1);
            assert_eq!(m1_spawns.len(), 1);
            assert_eq!(m0_spawns[0].gang_id, m1_spawns[0].gang_id);
            assert!(m0_spawns[0].gang_id.starts_with("wrk-gang-"));
            assert_eq!(m0_spawns[0].world_size, 2);
            assert_eq!(m0_spawns[0].rank, 0);
            assert_eq!(m1_spawns[0].rank, 1);
            assert_eq!(m0_spawns[0].transport, GangTransport::Jaccl);
            assert_eq!(m1_spawns[0].transport, GangTransport::Jaccl);
            assert_eq!(m0_spawns[0].peers.len(), 2);
            assert_eq!(m0_spawns[0].peers[0].peer_addr, "169.254.10.1");
            assert_eq!(m0_spawns[0].peers[1].peer_addr, "169.254.10.2");
            assert_eq!(m0_spawns[0].peers[0].vram_mb, 32768);
            assert_eq!(m0_spawns[0].peers[1].vram_mb, 32768);
            assert_eq!(
                m0_spawns[0].peers[1].collective_port,
                m0_spawns[0].peers[0].collective_port + 1
            );
        }

        let active_snaps = coord.tunnels.standby_snapshot().await;
        assert_eq!(active_snaps.len(), 2);
        assert!(active_snaps.iter().all(|s| s.busy && s.rdma_capable));
        assert_eq!(
            active_snaps[0].active_worker_id,
            active_snaps[1].active_worker_id
        );

        // PHASE 2B: Abruptly disconnect follower Rank 1 (`mac-1`) -> Gateway immediately fences Rank 0 (`mac-0`)!
        mac1_task.abort();
        for _ in 0..40 {
            let snaps = coord.tunnels.standby_snapshot().await;
            if snaps.len() == 1 && !snaps[0].busy && !coord.has_warm_worker("qwen-gang-72b").await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let fenced_snaps = coord.tunnels.standby_snapshot().await;
        assert_eq!(fenced_snaps.len(), 1);
        assert_eq!(fenced_snaps[0].node_id, "mac-0");
        assert!(
            !fenced_snaps[0].busy,
            "surviving Rank 0 must be fenced back to idle immediately on follower disconnect"
        );
        assert_eq!(mac0_obs.stops.load(Ordering::SeqCst), 1);
        assert!(!coord.has_warm_worker("qwen-gang-72b").await);

        // PHASE 3: Reconnect `mac-1` over Thunderbolt 4 IP Bridge (`rdma_device: None`) ->
        //          `transport=auto` negotiates `GangTransport::Ring`, then idle reaper stops BOTH ranks atomically!
        let (mac1_tb4_task, mac1_tb4_obs) =
            connect_mock_gang_mac(gw_addr, "mac-1", 32768, Some("169.254.10.2"), None).await;
        for _ in 0..30 {
            if coord.tunnels.standby_snapshot().await.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let ring_res: Value = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_gang_test")
            .json(&json!({
                "model": "qwen-gang-72b@tb-gang",
                "messages": [{ "role": "user", "content": "Wake TB4 TCP ring gang" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            ring_res["choices"][0]["message"]["content"].as_str(),
            Some("GANG_RING_mac-0_OK")
        );
        {
            let m0_spawns = mac0_obs.spawns.lock().await;
            let m1_spawns = mac1_tb4_obs.spawns.lock().await;
            assert_eq!(m0_spawns.len(), 2);
            assert_eq!(m1_spawns.len(), 1);
            assert_eq!(m0_spawns[1].transport, GangTransport::Ring);
            assert_eq!(m1_spawns[0].transport, GangTransport::Ring);
        }

        // Wait for idle reaper (`idleTimeoutSec: 1`) to scale BOTH ranks back to zero atomically
        for _ in 0..40 {
            let snaps = coord.tunnels.standby_snapshot().await;
            if snaps.len() == 2 && snaps.iter().all(|s| !s.busy) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let idle_snaps = coord.tunnels.standby_snapshot().await;
        assert_eq!(idle_snaps.len(), 2);
        assert!(idle_snaps.iter().all(|s| !s.busy));
        assert_eq!(mac0_obs.stops.load(Ordering::SeqCst), 2);
        assert_eq!(mac1_tb4_obs.stops.load(Ordering::SeqCst), 1);
        assert!(!coord.has_warm_worker("qwen-gang-72b").await);

        mac0_task.abort();
        mac1_tb4_task.abort();
        gw_srv.abort();
        cp_srv.abort();
        runpod_srv.abort();
        cloud_wrk_srv.abort();
    }

    #[tokio::test]
    async fn overflow_shard_route_enforces_cluster_token_streams_shards_and_blocks_traversal() {
        let tmp_base =
            std::env::temp_dir().join(format!("ngpu-gw-overflow-test-{}", uuid::Uuid::new_v4()));
        let overflow_root = tmp_base.join("s3-overflow");
        let bucket_dir = overflow_root.join("inference-weights");
        tokio::fs::create_dir_all(&bucket_dir).await.unwrap();

        let shard_bytes = b"SHARD_00016_BINARY_WEIGHT_PAYLOAD_OK";
        tokio::fs::write(bucket_dir.join("qwen.gguf.part.00016"), shard_bytes)
            .await
            .unwrap();
        tokio::fs::write(bucket_dir.join("qwen.gguf.manifest.json"), b"{}")
            .await
            .unwrap();

        let outside_secret = tmp_base.join("outside.part.00016");
        tokio::fs::write(&outside_secret, b"TOP_SECRET")
            .await
            .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_secret, bucket_dir.join("escape.part.00016")).unwrap();

        let coord = ScaleToZeroCoordinator::new(
            "http://127.0.0.1:3001".to_string(),
            "internal-sec".to_string(),
            "http://127.0.0.1:8080".to_string(),
            "cluster-overflow-secret".to_string(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_worker_control_router_with_overflow_dir(coord, overflow_root);
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();

        // 1. Missing or wrong x-cluster-token -> 401 Unauthorized
        let unauth = client
            .get(format!(
                "http://{addr}/internal/s3-overflow/inference-weights/qwen.gguf.part.00016"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // 2. Authenticated shard fetch -> 200 OK with exact binary content & Content-Length
        let ok_res = client
            .get(format!(
                "http://{addr}/internal/s3-overflow/inference-weights/qwen.gguf.part.00016"
            ))
            .header("x-cluster-token", "cluster-overflow-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(ok_res.status(), reqwest::StatusCode::OK);
        assert_eq!(ok_res.content_length(), Some(shard_bytes.len() as u64));
        assert_eq!(ok_res.bytes().await.unwrap().as_ref(), shard_bytes);

        // 3. Unknown shard -> 404 Not Found
        let missing_res = client
            .get(format!(
                "http://{addr}/internal/s3-overflow/inference-weights/qwen.gguf.part.00999"
            ))
            .header("x-cluster-token", "cluster-overflow-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(missing_res.status(), reqwest::StatusCode::NOT_FOUND);

        // 4. Non-.part. files, traversal segments, and symlinks outside overflow_root -> rejected (400)
        for bad_path in [
            "inference-weights/qwen.gguf.manifest.json",
            "inference-weights/.hidden.part.00016",
            "..%2Foutside/qwen.gguf.part.00016",
            "inference-weights/..%2Foutside.part.00016",
        ] {
            let bad_res = client
                .get(format!("http://{addr}/internal/s3-overflow/{bad_path}"))
                .header("x-cluster-token", "cluster-overflow-secret")
                .send()
                .await
                .unwrap();
            assert_eq!(
                bad_res.status(),
                reqwest::StatusCode::BAD_REQUEST,
                "expected 400 for {bad_path}"
            );
        }

        #[cfg(unix)]
        {
            let symlink_res = client
                .get(format!(
                    "http://{addr}/internal/s3-overflow/inference-weights/escape.part.00016"
                ))
                .header("x-cluster-token", "cluster-overflow-secret")
                .send()
                .await
                .unwrap();
            assert_eq!(symlink_res.status(), reqwest::StatusCode::BAD_REQUEST);
        }

        srv.abort();
        let _ = tokio::fs::remove_dir_all(&tmp_base).await;
    }

    #[tokio::test]
    async fn client_disconnect_emits_cancel_http_request_and_releases_worker_lease() {
        use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
        use futures_util::{SinkExt, StreamExt};
        use neargpu_protocol::{
            DeploymentRecord, GatewayToNodeFrame, ModelRecord, NodeToGatewayFrame, ProviderKind,
            ProviderRecord, ResolvedDeploymentTopology,
        };
        use tokio::net::TcpStream;
        use tokio_tungstenite::{
            client_async,
            tungstenite::{client::IntoClientRequest, protocol::Message},
        };

        let cp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cp_addr = cp_listener.local_addr().unwrap();
        let cp_app = Router::new()
            .route(
                "/internal/verify-key",
                post(|| async {
                    Json(json!({
                        "valid": true,
                        "keyId": "key-cancel-test",
                        "allowedModels": ["qwen-cancel"]
                    }))
                }),
            )
            .route(
                "/internal/deployments/{model_id}",
                get(|Path(model_id): Path<String>| async move {
                    Json(ResolvedDeploymentTopology {
                        deployment: DeploymentRecord {
                            id: "dep-cancel".to_string(),
                            model_id: model_id.clone(),
                            provider_id: "mac-cancel".to_string(),
                            fallback_provider_ids: vec![],
                            instance_type: "apple-silicon".to_string(),
                            fallback_instance_types: vec![],
                            min_replicas: 0,
                            max_replicas: 1,
                            max_concurrent_per_worker: 2,
                            idle_timeout_sec: 60,
                            status: "ready".to_string(),
                        },
                        model: ModelRecord {
                            id: model_id,
                            display_name: "Qwen Cancel".to_string(),
                            hf_repo: "Qwen/Qwen3".to_string(),
                            s3_uri: "s3://weights/qwen.gguf".to_string(),
                            format: "gguf".to_string(),
                            engine: EngineKind::Splash,
                            vram_required_mb: 4096,
                            engine_config: ModelEngineConfig {
                                context_length: 32768,
                                tool_call_grammar: true,
                                cache_reuse_tokens: 256,
                                speculative_decoding: None,
                                extra_args: vec![],
                            },
                        },
                        provider: ProviderRecord {
                            id: "mac-cancel".to_string(),
                            name: "Mac Cancel".to_string(),
                            kind: ProviderKind::RemoteNode,
                            endpoint_url: None,
                            region: "local".to_string(),
                            credentials: None,
                            s3_endpoint_url: None,
                        },
                        fallback_providers: vec![],
                        lora_adapters: vec![],
                    })
                }),
            )
            .route(
                "/internal/usage",
                post(|| async { (StatusCode::CREATED, Json(json!({ "id": "u-cancel" }))) }),
            );
        let cp_srv = tokio::spawn(async move {
            let _ = axum::serve(cp_listener, cp_app).await;
        });

        let cp_url = format!("http://{cp_addr}");
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let coord = ScaleToZeroCoordinator::new(
            cp_url.clone(),
            "sec".to_string(),
            format!("http://{gw_addr}"),
            "cluster-cancel-tok".to_string(),
        );
        let pub_state = PublicGatewayState {
            auth: Arc::new(AuthVerifier::new(cp_url.clone(), "sec".to_string())),
            coordinator: Arc::clone(&coord),
            http: reqwest::Client::new(),
            control_plane_url: cp_url,
            internal_secret: "sec".to_string(),
        };
        let gw_app = Router::new()
            .route("/v1/chat/completions", post(handle_chat_completions))
            .with_state(pub_state)
            .merge(build_worker_control_router(Arc::clone(&coord)));
        let gw_srv = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gw_app).await;
        });

        let ws_url = format!("ws://{gw_addr}/internal/tunnel");
        let mut ws_req = ws_url.into_client_request().unwrap();
        ws_req.headers_mut().insert(
            "x-cluster-token",
            axum::http::HeaderValue::from_static("cluster-cancel-tok"),
        );
        let tcp = TcpStream::connect(gw_addr).await.unwrap();
        let (ws_stream, _) = client_async(ws_req, tcp).await.unwrap();
        let (mut ws_sink, mut ws_rx) = ws_stream.split();

        let hello = serde_json::to_string(&NodeToGatewayFrame::StandbyHello {
            node_id: "mac-cancel".to_string(),
            hostname: "mac-cancel.local".to_string(),
            vram_mb: 32768,
            peer_addr: None,
            rdma_device: None,
        })
        .unwrap();
        ws_sink.send(Message::Text(hello.into())).await.unwrap();

        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<(String, String)>();
        let mut cancel_tx_opt = Some(cancel_tx);
        let mut active_req_stream_id: Option<String> = None;

        let node_task = tokio::spawn(async move {
            while let Some(Ok(msg)) = ws_rx.next().await {
                let Message::Text(txt) = msg else {
                    continue;
                };
                let Ok(frame) = serde_json::from_str::<GatewayToNodeFrame>(&txt) else {
                    continue;
                };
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
                        let _ = ws_sink.send(Message::Text(ready.into())).await;
                    }
                    GatewayToNodeFrame::HttpRequest { stream_id, .. } => {
                        active_req_stream_id = Some(stream_id.clone());
                        let head = serde_json::to_string(&NodeToGatewayFrame::HttpResponseHead {
                            stream_id: stream_id.clone(),
                            status: 200,
                            content_type: "text/event-stream".to_string(),
                            server: None,
                        })
                        .unwrap();
                        let chunk = serde_json::to_string(&NodeToGatewayFrame::HttpResponseChunk {
                            stream_id,
                            chunk_b64: BASE64.encode(
                                b"data: {\"choices\":[{\"delta\":{\"content\":\"PARTIAL\"}}]}\n\n",
                            ),
                        })
                        .unwrap();
                        let _ = ws_sink.send(Message::Text(head.into())).await;
                        let _ = ws_sink.send(Message::Text(chunk.into())).await;
                        // Intentionally do NOT send HttpResponseEnd: simulate an active generation stream
                    }
                    GatewayToNodeFrame::CancelHttpRequest { stream_id } => {
                        if let (Some(tx), Some(expected)) =
                            (cancel_tx_opt.take(), active_req_stream_id.clone())
                        {
                            let _ = tx.send((expected, stream_id));
                        }
                    }
                    GatewayToNodeFrame::StopEngine {
                        request_id,
                        worker_id,
                    } => {
                        let stopped = serde_json::to_string(&NodeToGatewayFrame::EngineStopped {
                            request_id,
                            worker_id,
                        })
                        .unwrap();
                        let _ = ws_sink.send(Message::Text(stopped.into())).await;
                    }
                }
            }
        });

        for _ in 0..20 {
            if !coord.tunnels.standby_snapshot().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_cancel")
            .json(&json!({
                "model": "qwen-cancel",
                "stream": true,
                "messages": [{ "role": "user", "content": "Start long stream then abort" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);

        // Read until "PARTIAL" arrives, then drop the client HTTP response stream immediately!
        let mut body_stream = resp.bytes_stream();
        let mut saw_partial = false;
        while let Some(Ok(chunk)) = body_stream.next().await {
            if String::from_utf8_lossy(&chunk).contains("PARTIAL") {
                saw_partial = true;
                break;
            }
        }
        assert!(saw_partial);
        drop(body_stream);

        let (expected_stream_id, cancelled_stream_id) =
            tokio::time::timeout(Duration::from_secs(3), cancel_rx)
                .await
                .expect("expected Gateway to send CancelHttpRequest upon client disconnect")
                .unwrap();
        assert_eq!(cancelled_stream_id, expected_stream_id);

        for _ in 0..30 {
            let fleet = coord.fleet_snapshot().await;
            if fleet.len() == 1 && fleet[0].in_flight == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(coord.fleet_snapshot().await[0].in_flight, 0);

        node_task.abort();
        gw_srv.abort();
        cp_srv.abort();
    }

    #[tokio::test]
    async fn cloud_spawn_preserves_authoritative_instance_id_across_ephemeral_tunnel_and_early_register_race()
     {
        use axum::routing::delete;
        use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
        use futures_util::{SinkExt, StreamExt};
        use neargpu_protocol::{
            DeploymentRecord, GatewayToNodeFrame, ModelRecord, NodeToGatewayFrame,
            PersistedWorkerLease, ProviderKind, ProviderRecord, ProviderRuntimeCredentials,
            ResolvedDeploymentTopology,
        };
        use serde_json::Value;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpStream;
        use tokio::sync::Mutex;
        use tokio_tungstenite::{
            client_async,
            tungstenite::{client::IntoClientRequest, protocol::Message},
        };

        let cloud_http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cloud_http_addr = cloud_http_listener.local_addr().unwrap();
        let cloud_http_srv = tokio::spawn(async move {
            let app = Router::new()
                .route("/health", get(|| async { StatusCode::OK }))
                .route(
                    "/v1/chat/completions",
                    post(|| async {
                        Json(json!({
                            "choices": [{ "message": { "role": "assistant", "content": "HTTP_RACE_OK" } }],
                            "usage": { "prompt_tokens": 5, "completion_tokens": 2 }
                        }))
                    }),
                );
            let _ = axum::serve(cloud_http_listener, app).await;
        });

        let spawned_count = Arc::new(AtomicUsize::new(0));
        let terminated_pods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let spawned_h = Arc::clone(&spawned_count);
        let terminated_h = Arc::clone(&terminated_pods);

        let runpod_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runpod_addr = runpod_listener.local_addr().unwrap();
        let runpod_srv = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/pods",
                    post(move |Json(payload): Json<Value>| {
                        let idx = spawned_h.fetch_add(1, Ordering::SeqCst) + 1;
                        let bootstrap_str = payload["env"]["WORKER_BOOTSTRAP_JSON"]
                            .as_str()
                            .unwrap()
                            .to_string();
                        assert_eq!(payload["env"]["WORKER_USE_TUNNEL"].as_str(), Some("1"));
                        let bootstrap: WorkerBootstrapPayload =
                            serde_json::from_str(&bootstrap_str).unwrap();

                        async move {
                            if idx == 1 {
                                // Pod 1: Normal post-spawn EphemeralHello tunnel registration with synthetic `local-*` ID
                                let real_pod_id = "pod_real_v2_999".to_string();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(40)).await;
                                    let gw_ws = format!(
                                        "{}/internal/tunnel",
                                        bootstrap
                                            .gateway_control_url
                                            .replacen("http://", "ws://", 1)
                                    );
                                    let mut ws_req = gw_ws.into_client_request().unwrap();
                                    if let Some(ref tok) = bootstrap.cluster_token {
                                        ws_req.headers_mut().insert(
                                            "x-cluster-token",
                                            axum::http::HeaderValue::from_str(tok).unwrap(),
                                        );
                                    }
                                    let host_port = bootstrap
                                        .gateway_control_url
                                        .trim_start_matches("http://");
                                    let tcp = TcpStream::connect(host_port).await.unwrap();
                                    let (ws_stream, _) = client_async(ws_req, tcp).await.unwrap();
                                    let (mut ws_sink, mut ws_rx) = ws_stream.split();

                                    let hello =
                                        serde_json::to_string(&NodeToGatewayFrame::EphemeralHello {
                                            registration: NodeRegistrationRequest {
                                                worker_id: "wrk-ephemeral-1".to_string(),
                                                provider_instance_id:
                                                    "local-synthetic-container-uuid".to_string(),
                                                deployment_id: bootstrap.deployment_id,
                                                model_id: bootstrap.model_id,
                                                inference_base_url: "tunnel://wrk-ephemeral-1"
                                                    .to_string(),
                                                join_token: bootstrap.join_token,
                                            },
                                        })
                                        .unwrap();
                                    ws_sink.send(Message::Text(hello.into())).await.unwrap();

                                    while let Some(Ok(msg)) = ws_rx.next().await {
                                        let Message::Text(txt) = msg else {
                                            continue;
                                        };
                                        if let Ok(GatewayToNodeFrame::HttpRequest {
                                            stream_id,
                                            ..
                                        }) = serde_json::from_str(&txt)
                                        {
                                            let head = serde_json::to_string(
                                                &NodeToGatewayFrame::HttpResponseHead {
                                                    stream_id: stream_id.clone(),
                                                    status: 200,
                                                    content_type: "application/json".to_string(),
                                                    server: None,
                                                },
                                            )
                                            .unwrap();
                                            let body = json!({
                                                "choices": [{ "message": { "role": "assistant", "content": "TUNNEL_CLOUD_OK" } }],
                                                "usage": { "prompt_tokens": 10, "completion_tokens": 3 }
                                            });
                                            let chunk = serde_json::to_string(
                                                &NodeToGatewayFrame::HttpResponseChunk {
                                                    stream_id: stream_id.clone(),
                                                    chunk_b64: BASE64
                                                        .encode(serde_json::to_vec(&body).unwrap()),
                                                },
                                            )
                                            .unwrap();
                                            let end = serde_json::to_string(
                                                &NodeToGatewayFrame::HttpResponseEnd {
                                                    stream_id,
                                                    error: None,
                                                },
                                            )
                                            .unwrap();
                                            let _ = ws_sink.send(Message::Text(head.into())).await;
                                            let _ = ws_sink.send(Message::Text(chunk.into())).await;
                                            let _ = ws_sink.send(Message::Text(end.into())).await;
                                        }
                                    }
                                });
                                (StatusCode::CREATED, Json(json!({ "id": real_pod_id })))
                            } else {
                                // Pod 2: Register with `local-race-uuid` BEFORE POST /pods returns `pod_real_race_777`!
                                let mut req = reqwest::Client::new()
                                    .post(format!(
                                        "{}/internal/nodes/register",
                                        bootstrap.gateway_control_url
                                    ))
                                    .json(&NodeRegistrationRequest {
                                        worker_id: "wrk-race-2".to_string(),
                                        provider_instance_id: "local-race-uuid".to_string(),
                                        deployment_id: bootstrap.deployment_id,
                                        model_id: bootstrap.model_id,
                                        inference_base_url: format!("http://{cloud_http_addr}"),
                                        join_token: bootstrap.join_token,
                                    });
                                if let Some(tok) = bootstrap.cluster_token {
                                    req = req.header("x-cluster-token", tok);
                                }
                                let reg_res = req.send().await.unwrap();
                                assert_eq!(reg_res.status(), reqwest::StatusCode::OK);
                                (
                                    StatusCode::CREATED,
                                    Json(json!({ "id": "pod_real_race_777" })),
                                )
                            }
                        }
                    }),
                )
                .route(
                    "/pods/{pod_id}",
                    delete(move |Path(pod_id): Path<String>| {
                        let term = Arc::clone(&terminated_h);
                        async move {
                            term.lock().await.push(pod_id);
                            StatusCode::NO_CONTENT
                        }
                    }),
                );
            let _ = axum::serve(runpod_listener, app).await;
        });

        let persisted_leases: Arc<Mutex<Vec<PersistedWorkerLease>>> =
            Arc::new(Mutex::new(Vec::new()));
        let leases_get = Arc::clone(&persisted_leases);
        let leases_post = Arc::clone(&persisted_leases);
        let leases_del = Arc::clone(&persisted_leases);

        let cp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cp_addr = cp_listener.local_addr().unwrap();
        let cp_srv = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/internal/verify-key",
                    post(|| async {
                        Json(json!({
                            "valid": true,
                            "keyId": "key-cloud-id-test",
                            "allowedModels": ["*"]
                        }))
                    }),
                )
                .route(
                    "/internal/deployments/{model_id}",
                    get(move |Path(model_id): Path<String>| async move {
                        Json(ResolvedDeploymentTopology {
                            deployment: DeploymentRecord {
                                id: "dep-cloud-id".to_string(),
                                model_id: model_id.clone(),
                                provider_id: "runpod-v2".to_string(),
                                fallback_provider_ids: vec![],
                                instance_type: "NVIDIA L40S".to_string(),
                                fallback_instance_types: vec![],
                                min_replicas: 0,
                                max_replicas: 1,
                                max_concurrent_per_worker: 2,
                                idle_timeout_sec: 1,
                                status: "ready".to_string(),
                            },
                            model: ModelRecord {
                                id: model_id,
                                display_name: "Qwen Cloud".to_string(),
                                hf_repo: "Qwen/Qwen3".to_string(),
                                s3_uri: "s3://weights/qwen.gguf".to_string(),
                                format: "gguf".to_string(),
                                engine: EngineKind::LlamaServer,
                                vram_required_mb: 8192,
                                engine_config: ModelEngineConfig {
                                    context_length: 8192,
                                    tool_call_grammar: true,
                                    cache_reuse_tokens: 256,
                                    speculative_decoding: None,
                                    extra_args: vec![],
                                },
                            },
                            provider: ProviderRecord {
                                id: "runpod-v2".to_string(),
                                name: "RunPod v2".to_string(),
                                kind: ProviderKind::Runpod,
                                endpoint_url: Some(format!("http://{runpod_addr}")),
                                region: "global".to_string(),
                                credentials: Some(ProviderRuntimeCredentials {
                                    api_key: Some("rp_v2_key".to_string()),
                                    ..Default::default()
                                }),
                                s3_endpoint_url: None,
                            },
                            fallback_providers: vec![],
                            lora_adapters: vec![],
                        })
                    }),
                )
                .route(
                    "/internal/leases",
                    get(move || {
                        let l = Arc::clone(&leases_get);
                        async move { Json(json!({ "leases": l.lock().await.clone() })) }
                    })
                    .post(move |Json(payload): Json<PersistedWorkerLease>| {
                        let l = Arc::clone(&leases_post);
                        async move {
                            let mut guard = l.lock().await;
                            guard.retain(|x| x.worker_id != payload.worker_id);
                            guard.push(payload);
                            (StatusCode::CREATED, Json(json!({ "ok": true })))
                        }
                    }),
                )
                .route(
                    "/internal/leases/{worker_id}",
                    delete(move |Path(worker_id): Path<String>| {
                        let l = Arc::clone(&leases_del);
                        async move {
                            l.lock().await.retain(|x| x.worker_id != worker_id);
                            Json(json!({ "workerId": worker_id, "deleted": true }))
                        }
                    }),
                )
                .route(
                    "/internal/usage",
                    post(|| async { (StatusCode::CREATED, Json(json!({ "id": "u-cloud" }))) }),
                );
            let _ = axum::serve(cp_listener, app).await;
        });

        let cp_url = format!("http://{cp_addr}");
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let coord = ScaleToZeroCoordinator::new(
            cp_url.clone(),
            "sec".to_string(),
            format!("http://{gw_addr}"),
            "cluster-cloud-id-tok".to_string(),
        );
        let pub_state = PublicGatewayState {
            auth: Arc::new(AuthVerifier::new(cp_url.clone(), "sec".to_string())),
            coordinator: Arc::clone(&coord),
            http: reqwest::Client::new(),
            control_plane_url: cp_url,
            internal_secret: "sec".to_string(),
        };
        let gw_app = Router::new()
            .route("/v1/chat/completions", post(handle_chat_completions))
            .with_state(pub_state)
            .merge(build_worker_control_router(Arc::clone(&coord)));
        let gw_srv = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gw_app).await;
        });

        let client = reqwest::Client::new();

        // 1. Ephemeral tunnel cloud pod (`WORKER_USE_TUNNEL=1`) overrides `local-*` with `pod_real_v2_999`
        let res1: Value = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_cloud_id")
            .json(&json!({
                "model": "qwen-cloud-tunnel",
                "messages": [{ "role": "user", "content": "Hello tunnel pod" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            res1["choices"][0]["message"]["content"].as_str(),
            Some("TUNNEL_CLOUD_OK")
        );

        let fleet1 = coord.fleet_snapshot().await;
        assert_eq!(fleet1.len(), 1);
        assert_eq!(fleet1[0].provider_instance_id, "pod_real_v2_999");
        let lease = only_lease(&persisted_leases).await;
        assert_eq!(lease.provider_instance_id, "pod_real_v2_999");

        // Wait for 1s idle reaper -> terminates `pod_real_v2_999` (never `local-synthetic-container-uuid`)!
        for _ in 0..40 {
            if !coord.has_warm_worker("qwen-cloud-tunnel").await
                && persisted_leases.lock().await.is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        assert_eq!(
            terminated_pods.lock().await.as_slice(),
            &["pod_real_v2_999".to_string()]
        );

        // 2. Pre-spawn registration race reconciles `local-race-uuid` to `pod_real_race_777`
        let res2: Value = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_cloud_id")
            .json(&json!({
                "model": "qwen-cloud-race",
                "messages": [{ "role": "user", "content": "Hello early register pod" }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            res2["choices"][0]["message"]["content"].as_str(),
            Some("HTTP_RACE_OK")
        );

        for _ in 0..20 {
            let fleet = coord.fleet_snapshot().await;
            if fleet
                .iter()
                .any(|w| w.provider_instance_id == "pod_real_race_777")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let lease = only_lease(&persisted_leases).await;
        assert_eq!(lease.provider_instance_id, "pod_real_race_777");

        for _ in 0..40 {
            if !coord.has_warm_worker("qwen-cloud-race").await
                && persisted_leases.lock().await.is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        assert_eq!(
            terminated_pods.lock().await.as_slice(),
            &[
                "pod_real_v2_999".to_string(),
                "pod_real_race_777".to_string()
            ]
        );

        gw_srv.abort();
        cp_srv.abort();
        runpod_srv.abort();
        cloud_http_srv.abort();
    }
}
