mod auth_cache;
mod coordinator;
mod proxy;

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
                    Json(json!({ "workers": coord.fleet_snapshot().await })).into_response()
                },
            ),
        )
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
}
