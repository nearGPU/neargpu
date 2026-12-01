use crate::{
    auth_cache::AuthVerifier,
    coordinator::{ScaleToZeroCoordinator, compute_prefix_hash},
};
use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{info, warn};

#[derive(Clone)]
pub struct PublicGatewayState {
    pub auth: Arc<AuthVerifier>,
    pub coordinator: Arc<ScaleToZeroCoordinator>,
    pub http: reqwest::Client,
    pub control_plane_url: String,
    pub internal_secret: String,
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    let body = json!({
        "error": {
            "message": msg.into(),
            "type": "neargpu_gateway_error",
        }
    });
    (status, Json(body)).into_response()
}

pub async fn handle_list_models(
    State(state): State<PublicGatewayState>,
    headers: HeaderMap,
) -> Response {
    let caller = match state.auth.verify_headers(&headers).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_error(StatusCode::UNAUTHORIZED, "Invalid or missing API key"),
        Err(err) => {
            warn!(error = %err, "auth verification failed");
            return json_error(StatusCode::BAD_GATEWAY, "Control plane auth unreachable");
        }
    };

    let resp = match state
        .http
        .get(format!("{}/api/v1/models", state.control_plane_url))
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => return json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    };

    let body: Value = resp.json().await.unwrap_or_else(|_| json!({ "models": [] }));
    let mut data = Vec::new();
    if let Some(arr) = body.get("models").and_then(|m| m.as_array()) {
        for m in arr {
            if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                if caller.can_access_model(id) {
                    data.push(json!({
                        "id": id,
                        "object": "model",
                        "created": 1764547200,
                        "owned_by": "neargpu",
                    }));
                }
            }
        }
    }

    Json(json!({
        "object": "list",
        "data": data,
    }))
    .into_response()
}

pub async fn handle_chat_completions(
    State(state): State<PublicGatewayState>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    proxy_inference_request(state, headers, body_bytes, "/v1/chat/completions").await
}

pub async fn handle_anthropic_messages(
    State(state): State<PublicGatewayState>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    proxy_inference_request(state, headers, body_bytes, "/v1/messages").await
}

pub async fn handle_anthropic_count_tokens(
    State(state): State<PublicGatewayState>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    proxy_inference_request(state, headers, body_bytes, "/v1/messages/count_tokens").await
}

async fn proxy_inference_request(
    state: PublicGatewayState,
    headers: HeaderMap,
    body_bytes: Bytes,
    upstream_path: &'static str,
) -> Response {
    let request_start = Instant::now();

    let caller = match state.auth.verify_headers(&headers).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_error(StatusCode::UNAUTHORIZED, "Invalid or missing API key"),
        Err(err) => {
            warn!(error = %err, "auth verification failed");
            return json_error(StatusCode::BAD_GATEWAY, "Control plane auth unreachable");
        }
    };

    let payload: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, format!("Invalid JSON: {err}")),
    };

    let model_id = payload
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("qwen-coder")
        .to_string();

    if !caller.can_access_model(&model_id) {
        return json_error(
            StatusCode::FORBIDDEN,
            format!("API key not authorized for model '{model_id}'"),
        );
    }

    let is_streaming = payload
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let prefix_hash = compute_prefix_hash(&payload);
    let is_warm = state.coordinator.has_warm_worker(&model_id).await;

    // Streaming requests hitting a scaled-to-zero deployment immediately open an SSE stream
    // and emit `: keepalive` comment frames while the GPU worker provisions and loads weights.
    if is_streaming && !is_warm {
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
        let state_bg = state.clone();
        let key_id = caller.key_id.clone();

        tokio::spawn(async move {
            let _ = tx
                .send(Ok(Bytes::from_static(
                    b": keepalive waking private gpu worker\n\n",
                )))
                .await;

            let acquire_fut = state_bg.coordinator.acquire_worker(&model_id, prefix_hash);
            tokio::pin!(acquire_fut);

            let mut keepalive_tick = tokio::time::interval(Duration::from_millis(1500));
            keepalive_tick.tick().await; // consume immediate tick

            let lease = loop {
                tokio::select! {
                    res = &mut acquire_fut => {
                        match res {
                            Ok(l) => break l,
                            Err(err) => {
                                let err_evt = format!(
                                    "data: {}\n\ndata: [DONE]\n\n",
                                    json!({ "error": { "message": err.to_string() } })
                                );
                                let _ = tx.send(Ok(Bytes::from(err_evt))).await;
                                return;
                            }
                        }
                    }
                    _ = keepalive_tick.tick() => {
                        if tx.send(Ok(Bytes::from_static(b": keepalive loading model weights\n\n"))).await.is_err() {
                            return;
                        }
                    }
                }
            };

            let cold_start_ms = lease.cold_start_ms;
            let upstream_url = format!("{}{}", lease.worker.inference_base_url, upstream_path);
            let mut req_builder = state_bg
                .http
                .post(&upstream_url)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body_bytes);

            if let Some(anth_ver) = headers.get("anthropic-version") {
                req_builder = req_builder.header("anthropic-version", anth_ver);
            }

            match req_builder.send().await {
                Ok(up_resp) => {
                    let mut byte_stream = up_resp.bytes_stream();
                    while let Some(chunk_res) = byte_stream.next().await {
                        match chunk_res {
                            Ok(chunk) => {
                                if tx.send(Ok(chunk)).await.is_err() {
                                    break;
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "upstream SSE stream error");
                                break;
                            }
                        }
                    }
                }
                Err(err) => {
                    let err_evt = format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({ "error": { "message": err.to_string() } })
                    );
                    let _ = tx.send(Ok(Bytes::from(err_evt))).await;
                }
            }

            record_usage_async(
                &state_bg,
                key_id,
                lease.worker.deployment_id.clone(),
                model_id.clone(),
                lease.worker.worker_id.clone(),
                0,
                0,
                cold_start_ms,
                request_start.elapsed().as_millis() as u64,
            );
            drop(lease);
        });

        let stream = ReceiverStream::new(rx);
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::CONNECTION, "keep-alive")
            .body(Body::from_stream(stream))
            .unwrap();
    }

    // Warm streaming OR non-streaming request (cold or warm): acquire lease before sending response headers
    let lease = match state.coordinator.acquire_worker(&model_id, prefix_hash).await {
        Ok(l) => l,
        Err(err) => return json_error(StatusCode::SERVICE_UNAVAILABLE, err.to_string()),
    };

    let cold_start_ms = lease.cold_start_ms;
    let upstream_url = format!("{}{}", lease.worker.inference_base_url, upstream_path);
    let mut req_builder = state
        .http
        .post(&upstream_url)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body_bytes);

    if let Some(anth_ver) = headers.get("anthropic-version") {
        req_builder = req_builder.header("anthropic-version", anth_ver);
    }

    let up_resp = match req_builder.send().await {
        Ok(r) => r,
        Err(err) => return json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    };

    let status = StatusCode::from_u16(up_resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let content_type = up_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    if is_streaming {
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
        let state_bg = state.clone();
        let key_id = caller.key_id;

        tokio::spawn(async move {
            let mut byte_stream = up_resp.bytes_stream();
            while let Some(chunk_res) = byte_stream.next().await {
                if let Ok(chunk) = chunk_res {
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                } else {
                    break;
                }
            }
            record_usage_async(
                &state_bg,
                key_id,
                lease.worker.deployment_id.clone(),
                model_id.clone(),
                lease.worker.worker_id.clone(),
                0,
                0,
                cold_start_ms,
                request_start.elapsed().as_millis() as u64,
            );
            drop(lease);
        });

        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(ReceiverStream::new(rx)))
            .unwrap();
    }

    // Non-streaming JSON response: extract exact token usage before releasing worker lease
    let resp_bytes = match up_resp.bytes().await {
        Ok(b) => b,
        Err(err) => return json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    };

    let (prompt_tokens, completion_tokens) = serde_json::from_slice::<Value>(&resp_bytes)
        .ok()
        .map(|v| {
            let pt = v
                .pointer("/usage/prompt_tokens")
                .or_else(|| v.pointer("/usage/input_tokens"))
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32;
            let ct = v
                .pointer("/usage/completion_tokens")
                .or_else(|| v.pointer("/usage/output_tokens"))
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u32;
            (pt, ct)
        })
        .unwrap_or((0, 0));

    info!(
        model = %model_id,
        worker = %lease.worker.worker_id,
        cold_start_ms = cold_start_ms,
        prompt_tokens = prompt_tokens,
        completion_tokens = completion_tokens,
        "completed non-streaming inference request"
    );

    record_usage_async(
        &state,
        caller.key_id,
        lease.worker.deployment_id.clone(),
        model_id,
        lease.worker.worker_id.clone(),
        prompt_tokens,
        completion_tokens,
        cold_start_ms,
        request_start.elapsed().as_millis() as u64,
    );
    drop(lease);

    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(resp_bytes))
        .unwrap()
}

#[allow(clippy::too_many_arguments)]
fn record_usage_async(
    state: &PublicGatewayState,
    api_key_id: String,
    deployment_id: String,
    model_id: String,
    worker_id: String,
    prompt_tokens: u32,
    completion_tokens: u32,
    cold_start_ms: u64,
    total_latency_ms: u64,
) {
    let http = state.http.clone();
    let url = format!("{}/internal/usage", state.control_plane_url);
    let secret = state.internal_secret.clone();
    tokio::spawn(async move {
        let _ = http
            .post(&url)
            .header("x-internal-secret", secret)
            .json(&json!({
                "apiKeyId": api_key_id,
                "deploymentId": deployment_id,
                "modelId": model_id,
                "workerId": worker_id,
                "promptTokens": prompt_tokens,
                "completionTokens": completion_tokens,
                "coldStartMs": cold_start_ms,
                "totalLatencyMs": total_latency_ms,
            }))
            .send()
            .await;
    });
}
