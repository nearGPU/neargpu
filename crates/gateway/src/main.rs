mod auth_cache;
mod coordinator;
mod proxy;

use anyhow::Result;
use auth_cache::AuthVerifier;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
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

    let gateway_control_url = format!("http://{internal_addr}");
    let coordinator = ScaleToZeroCoordinator::new(
        control_plane_url.clone(),
        internal_secret.clone(),
        gateway_control_url,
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
        .with_state(pub_state);

    let internal_router = Router::new()
        .route(
            "/internal/bootstrap/{join_token}",
            get(
                |State(coord): State<Arc<ScaleToZeroCoordinator>>,
                 Path(join_token): Path<String>| async move {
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
                 Json(req): Json<NodeRegistrationRequest>| async move {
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
                 Json(req): Json<NodeHeartbeatRequest>| async move {
                    coord.heartbeat(&req.model_id, &req.worker_id).await;
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/internal/fleet",
            get(|State(coord): State<Arc<ScaleToZeroCoordinator>>| async move {
                Json(json!({ "workers": coord.fleet_snapshot().await }))
            }),
        )
        .with_state(coordinator);

    let pub_listener = TcpListener::bind(&public_addr).await?;
    let int_listener = TcpListener::bind(&internal_addr).await?;

    info!(
        public_ingress = %format!("http://{public_addr}"),
        internal_control = %format!("http://{internal_addr}"),
        "Rust scale-to-zero inference gateway listening"
    );

    tokio::try_join!(
        axum::serve(pub_listener, public_router),
        axum::serve(int_listener, internal_router),
    )?;

    Ok(())
}
