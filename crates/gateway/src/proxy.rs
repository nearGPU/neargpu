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
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use neargpu_protocol::EngineKind;
use neargpu_provisioner::{http_client, successful};
use reqwest::Method;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{info, warn};

#[derive(Clone)]
pub struct PublicGatewayState {
    auth: Arc<AuthVerifier>,
    coordinator: Arc<ScaleToZeroCoordinator>,
    /// For the engines. Their replies can take long, so only connecting has a limit here.
    http: reqwest::Client,
}

impl PublicGatewayState {
    pub fn new(coordinator: Arc<ScaleToZeroCoordinator>) -> Self {
        let http = http_client()
            .connect_timeout(Duration::from_secs(15))
            .build();
        Self {
            auth: Arc::new(AuthVerifier::new(coordinator.control_plane.clone())),
            coordinator,
            http: http.expect("building an HTTP client needs nothing from outside"),
        }
    }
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

/// Tells the client of a streamed reply that it has failed, in the format of the endpoint. The empty line
/// comes first because the reply may have broken off in the middle of an event.
fn error_event(upstream_path: &str, message: &str) -> Bytes {
    let event = if upstream_path == "/v1/messages" {
        let error = json!({ "type": "api_error", "message": message });
        let data = json!({ "type": "error", "error": error });
        format!("\n\nevent: error\ndata: {data}\n\n")
    } else {
        let error = json!({ "message": message, "type": "neargpu_gateway_error" });
        format!("\n\ndata: {}\n\n", json!({ "error": error }))
    };
    Bytes::from(event)
}

/// The reason in an engine's error reply. `mlx-lm` sends it as a string, other engines in an object.
fn refusal_reason(status: StatusCode, body: &[u8]) -> String {
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    body.pointer("/error/message")
        .or_else(|| body.get("error"))
        .and_then(Value::as_str)
        .map_or_else(
            || format!("the engine answered with {status}"),
            str::to_string,
        )
}

pub fn parse_model_selector(raw_model: &str) -> Result<(&str, Option<&str>), &'static str> {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return Err("Model ID must not be empty");
    }
    if let Some((base, prov)) = trimmed.split_once('@') {
        let base = base.trim();
        let prov = prov.trim();
        if base.is_empty() || prov.is_empty() || prov.contains('@') {
            return Err("Invalid model@provider selector; expected '<modelId>@<providerId>'");
        }
        return Ok((base, Some(prov)));
    }
    Ok((trimmed, None))
}

/// The provider that the header names, if any. A name that cannot be read is an error, because without it
/// the request would go to the default provider.
fn extract_provider_header(headers: &HeaderMap) -> Result<Option<String>, &'static str> {
    let Some(value) = headers.get("x-ngpu-provider") else {
        return Ok(None);
    };
    let name = std::str::from_utf8(value.as_bytes())
        .map_err(|_| "The provider in the header x-ngpu-provider is not valid UTF-8")?
        .trim();
    Ok((!name.is_empty()).then(|| name.to_string()))
}

pub async fn handle_list_models(
    State(state): State<PublicGatewayState>,
    headers: HeaderMap,
) -> Response {
    let caller = match state.auth.verify_headers(&headers).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_error(StatusCode::UNAUTHORIZED, "Invalid or missing API key"),
        Err(err) => {
            warn!(error = %format!("{err:#}"), "auth verification failed");
            return json_error(StatusCode::BAD_GATEWAY, "Control plane auth unreachable");
        }
    };

    let control_plane = &state.coordinator.control_plane;
    let models_fut = control_plane.request(Method::GET, "/api/v1/models").send();
    let deps_fut = control_plane
        .request(Method::GET, "/api/v1/deployments")
        .send();
    let (models_res, deps_res) = tokio::join!(models_fut, deps_fut);

    let resp = match models_res {
        Ok(r) => r,
        Err(err) => return json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    };

    let body: Value = resp
        .json()
        .await
        .unwrap_or_else(|_| json!({ "models": [] }));

    let mut providers_by_model: HashMap<String, Vec<String>> = HashMap::new();
    if let Ok(d_resp) = deps_res
        && d_resp.status().is_success()
        && let Ok(deps_body) = d_resp.json::<Value>().await
        && let Some(dep_arr) = deps_body.get("deployments").and_then(Value::as_array)
    {
        for dep in dep_arr {
            let Some(model_id) = dep.get("modelId").and_then(Value::as_str) else {
                continue;
            };
            let entry = providers_by_model.entry(model_id.to_string()).or_default();
            if let Some(primary_id) = dep.get("providerId").and_then(Value::as_str)
                && !primary_id.is_empty()
                && !entry.iter().any(|p| p == primary_id)
            {
                entry.push(primary_id.to_string());
            }
            if let Some(fb_arr) = dep.get("fallbackProviderIds").and_then(Value::as_array) {
                for fb in fb_arr.iter().filter_map(Value::as_str) {
                    if !fb.is_empty() && !entry.iter().any(|p| p == fb) {
                        entry.push(fb.to_string());
                    }
                }
            }
        }
    }

    let mut data = Vec::new();
    if let Some(arr) = body.get("models").and_then(|m| m.as_array()) {
        for m in arr {
            if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                if caller.can_access_target(id, caller.provider_id.as_deref()) {
                    data.push(json!({
                        "id": id,
                        "object": "model",
                        "created": 1764547200,
                        "owned_by": "neargpu",
                    }));
                }
                if let Some(providers) = providers_by_model.get(id) {
                    for prov_id in providers {
                        if caller.can_access_target(id, Some(prov_id)) {
                            data.push(json!({
                                "id": format!("{id}@{prov_id}"),
                                "object": "model",
                                "created": 1764547200,
                                "owned_by": "neargpu",
                            }));
                        }
                    }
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
            warn!(error = %format!("{err:#}"), "auth verification failed");
            return json_error(StatusCode::BAD_GATEWAY, "Control plane auth unreachable");
        }
    };

    let mut payload: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, format!("Invalid JSON: {err}")),
    };

    let raw_model_field = payload
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("qwen-coder")
        .to_string();

    let (model_id, inline_provider) = match parse_model_selector(&raw_model_field) {
        Ok((base, prov)) => (base.to_string(), prov.map(str::to_string)),
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
    };

    let header_provider = match extract_provider_header(&headers) {
        Ok(provider) => provider,
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
    };

    let target_provider = inline_provider
        .or(header_provider)
        .or_else(|| caller.provider_id.clone());

    if !caller.can_access_target(&model_id, target_provider.as_deref()) {
        let requested_desc = match target_provider.as_deref() {
            Some(p) => format!("{model_id}@{p}"),
            None => model_id,
        };
        return json_error(
            StatusCode::FORBIDDEN,
            format!("API key not authorized for model '{requested_desc}'"),
        );
    }

    let is_streaming = payload
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let prefix_hash = compute_prefix_hash(&payload);
    let upstream_body = prepare_upstream_body(
        body_bytes,
        &mut payload,
        &model_id,
        upstream_path,
        is_streaming,
    );
    let is_warm = state
        .coordinator
        .has_warm_worker_for_target(&model_id, target_provider.as_deref())
        .await;

    // Streaming requests hitting a scaled-to-zero deployment immediately open an SSE stream
    // and emit `: keepalive` comment frames while the GPU worker provisions and loads weights.
    if is_streaming && !is_warm {
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
        let state_bg = state.clone();
        let key_id = caller.key_id.clone();
        let target_bg = target_provider.clone();

        tokio::spawn(async move {
            let _ = tx
                .send(Ok(Bytes::from_static(
                    b": keepalive waking private gpu worker\n\n",
                )))
                .await;

            let acquire_fut = state_bg.coordinator.acquire_worker_for_target(
                &model_id,
                target_bg.as_deref(),
                prefix_hash,
            );
            tokio::pin!(acquire_fut);

            let mut keepalive_tick = tokio::time::interval(Duration::from_millis(1500));
            keepalive_tick.tick().await; // consume immediate tick

            let lease = loop {
                tokio::select! {
                    _ = tx.closed() => {
                        return;
                    }
                    res = &mut acquire_fut => {
                        match res {
                            Ok(l) => break l,
                            Err(err) => {
                                let event = error_event(upstream_path, &err.to_string());
                                let _ = tx.send(Ok(event)).await;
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
            let upstream_start = Instant::now();
            let dispatch_res = tokio::select! {
                _ = tx.closed() => {
                    drop(lease);
                    return;
                }
                res = dispatch_upstream_request(
                    &state_bg,
                    &lease.worker.inference_base_url,
                    upstream_path,
                    &headers,
                    upstream_body,
                ) => res,
            };
            let mut upstream_server_hdr: Option<String> = None;
            let sse_observer = match dispatch_res {
                Ok((status, content_type, server_hdr, byte_stream)) if status.is_success() => {
                    upstream_server_hdr = server_hdr;
                    relay_stream(
                        byte_stream,
                        &content_type,
                        upstream_path,
                        &tx,
                        request_start,
                        upstream_start,
                    )
                    .await
                }
                refused => {
                    // The client already reads an event stream, so it cannot get the status any more
                    let reason = match refused {
                        Ok((status, _, server_hdr, mut byte_stream)) => {
                            upstream_server_hdr = server_hdr;
                            let mut body = BytesMut::new();
                            while let Some(Ok(chunk)) = byte_stream.next().await {
                                body.extend_from_slice(&chunk);
                            }
                            refusal_reason(status, &body)
                        }
                        Err(err) => {
                            log_unanswered(&lease.worker.worker_id, &err);
                            err.to_string()
                        }
                    };
                    let _ = tx.send(Ok(error_event(upstream_path, &reason))).await;
                    SseUsageObserver::new()
                }
            };
            let client_total_ms = request_start.elapsed().as_millis() as u64;
            let upstream_total_ms = upstream_start.elapsed().as_millis() as u64;
            let (prompt_tok_per_sec, generation_tok_per_sec) =
                sse_observer.resolved_speeds(upstream_total_ms);
            let engine_version = sse_observer
                .system_fingerprint
                .clone()
                .or(upstream_server_hdr);

            record_usage_async(
                &state_bg,
                UsageEventSubmission {
                    api_key_id: key_id,
                    deployment_id: lease.worker.deployment_id.clone(),
                    model_id: model_id.clone(),
                    provider_id: Some(lease.worker.provider_record.id.clone()),
                    worker_id: lease.worker.worker_id.clone(),
                    engine: lease
                        .worker
                        .engine
                        .as_ref()
                        .map(EngineKind::as_str)
                        .map(str::to_string),
                    engine_version,
                    prompt_tokens: sse_observer.prompt_tokens,
                    completion_tokens: sse_observer.completion_tokens,
                    cached_tokens: sse_observer.cached_tokens,
                    prompt_tok_per_sec,
                    generation_tok_per_sec,
                    ttft_ms: sse_observer.ttft_ms.unwrap_or(0),
                    cold_start_ms,
                    total_latency_ms: client_total_ms,
                },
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
    let lease = match state
        .coordinator
        .acquire_worker_for_target(&model_id, target_provider.as_deref(), prefix_hash)
        .await
    {
        Ok(l) => l,
        Err(err) => return json_error(StatusCode::SERVICE_UNAVAILABLE, err.to_string()),
    };

    let cold_start_ms = lease.cold_start_ms;
    let upstream_start = Instant::now();
    let (status, content_type, server_hdr, mut byte_stream) = match dispatch_upstream_request(
        &state,
        &lease.worker.inference_base_url,
        upstream_path,
        &headers,
        upstream_body,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            log_unanswered(&lease.worker.worker_id, &err);
            return json_error(StatusCode::BAD_GATEWAY, err.to_string());
        }
    };

    if is_streaming {
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
        let state_bg = state.clone();
        let key_id = caller.key_id;
        let relayed_type = content_type.clone();

        tokio::spawn(async move {
            let sse_observer = relay_stream(
                byte_stream,
                &relayed_type,
                upstream_path,
                &tx,
                request_start,
                upstream_start,
            )
            .await;
            let client_total_ms = request_start.elapsed().as_millis() as u64;
            let upstream_total_ms = upstream_start.elapsed().as_millis() as u64;
            let (prompt_tok_per_sec, generation_tok_per_sec) =
                sse_observer.resolved_speeds(upstream_total_ms);
            let engine_version = sse_observer.system_fingerprint.clone().or(server_hdr);

            record_usage_async(
                &state_bg,
                UsageEventSubmission {
                    api_key_id: key_id,
                    deployment_id: lease.worker.deployment_id.clone(),
                    model_id: model_id.clone(),
                    provider_id: Some(lease.worker.provider_record.id.clone()),
                    worker_id: lease.worker.worker_id.clone(),
                    engine: lease
                        .worker
                        .engine
                        .as_ref()
                        .map(EngineKind::as_str)
                        .map(str::to_string),
                    engine_version,
                    prompt_tokens: sse_observer.prompt_tokens,
                    completion_tokens: sse_observer.completion_tokens,
                    cached_tokens: sse_observer.cached_tokens,
                    prompt_tok_per_sec,
                    generation_tok_per_sec,
                    ttft_ms: sse_observer.ttft_ms.unwrap_or(0),
                    cold_start_ms,
                    total_latency_ms: client_total_ms,
                },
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

    // Non-streaming JSON response: collect body bytes from unified stream before releasing worker lease
    let mut collected = BytesMut::new();
    while let Some(chunk_res) = byte_stream.next().await {
        match chunk_res {
            Ok(chunk) => collected.extend_from_slice(&chunk),
            Err(err) => return json_error(StatusCode::BAD_GATEWAY, err.to_string()),
        }
    }
    let resp_bytes = collected.freeze();
    let parsed_usage = extract_non_streaming_usage(&resp_bytes);
    let engine_version = parsed_usage.system_fingerprint.or(server_hdr);

    let total_latency_ms = request_start.elapsed().as_millis() as u64;
    info!(
        model = %model_id,
        worker = %lease.worker.worker_id,
        cold_start_ms = cold_start_ms,
        prompt_tokens = parsed_usage.prompt_tokens,
        completion_tokens = parsed_usage.completion_tokens,
        cached_tokens = parsed_usage.cached_tokens,
        "completed non-streaming inference request"
    );

    record_usage_async(
        &state,
        UsageEventSubmission {
            api_key_id: caller.key_id,
            deployment_id: lease.worker.deployment_id.clone(),
            model_id,
            provider_id: Some(lease.worker.provider_record.id.clone()),
            worker_id: lease.worker.worker_id.clone(),
            engine: lease
                .worker
                .engine
                .as_ref()
                .map(EngineKind::as_str)
                .map(str::to_string),
            engine_version,
            prompt_tokens: parsed_usage.prompt_tokens,
            completion_tokens: parsed_usage.completion_tokens,
            cached_tokens: parsed_usage.cached_tokens,
            prompt_tok_per_sec: parsed_usage.prompt_tok_per_sec,
            generation_tok_per_sec: parsed_usage.generation_tok_per_sec,
            ttft_ms: 0,
            cold_start_ms,
            total_latency_ms,
        },
    );
    drop(lease);

    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(resp_bytes))
        .unwrap()
}

pub type BoxedByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send>>;

fn with_stream_idle_timeout<S>(inner: S, idle_timeout: Duration) -> BoxedByteStream
where
    S: Stream<Item = Result<Bytes, io::Error>> + Send + 'static,
{
    Box::pin(futures_util::stream::unfold(
        (Box::pin(inner), false),
        move |(mut stream, terminated)| async move {
            if terminated {
                return None;
            }
            match tokio::time::timeout(idle_timeout, stream.next()).await {
                Ok(Some(Ok(chunk))) => Some((Ok(chunk), (stream, false))),
                Ok(Some(Err(err))) => Some((Err(err), (stream, true))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "upstream response stream stalled for {:.1}s without emitting bytes",
                            idle_timeout.as_secs_f64()
                        ),
                    )),
                    (stream, true),
                )),
            }
        },
    ))
}

/// Passes a streamed reply on to the client. An event stream that breaks off gets an error at its end,
/// because the client would otherwise take what it has for the whole reply.
async fn relay_stream(
    mut upstream: BoxedByteStream,
    content_type: &str,
    upstream_path: &str,
    client: &mpsc::Sender<Result<Bytes, io::Error>>,
    request_start: Instant,
    upstream_start: Instant,
) -> SseUsageObserver {
    let ms_since = |start: Instant| start.elapsed().as_millis() as u64;
    let mut observer = SseUsageObserver::new();
    let ended_by = loop {
        let chunk = tokio::select! {
            () = client.closed() => break None,
            chunk = upstream.next() => chunk,
        };
        match chunk {
            Some(Ok(chunk)) => {
                observer.observe_chunk_with_upstream(
                    &chunk,
                    ms_since(request_start),
                    ms_since(upstream_start),
                );
                if client.send(Ok(chunk)).await.is_err() {
                    break None;
                }
            }
            Some(Err(err)) => break Some(err.to_string()),
            None => break Some("the engine closed the connection".to_string()),
        }
    };
    drop(upstream);
    observer.finish_with_upstream(ms_since(request_start), ms_since(upstream_start));
    if let Some(reason) = ended_by
        && !observer.reached_end
        && content_type.starts_with("text/event-stream")
    {
        let message = format!("the reply broke off: {reason}");
        warn!("{message}");
        let _ = client.send(Ok(error_event(upstream_path, &message))).await;
    }
    observer
}

/// Writes down why a worker has not answered. The client gets only the outermost part of the error.
fn log_unanswered(worker_id: &str, err: &anyhow::Error) {
    warn!(
        worker_id = %worker_id,
        error = %format!("{err:#}"),
        "a worker has not answered a request"
    );
}

async fn dispatch_upstream_request(
    state: &PublicGatewayState,
    inference_base_url: &str,
    upstream_path: &str,
    client_headers: &HeaderMap,
    body: Bytes,
) -> anyhow::Result<(StatusCode, String, Option<String>, BoxedByteStream)> {
    let stream_idle_timeout = state.coordinator.upstream_stream_idle_timeout();
    if let Some(worker_id) = inference_base_url.strip_prefix("tunnel://") {
        let mut fwd_headers = vec![("content-type".to_string(), "application/json".to_string())];
        if let Some(anth_ver) = client_headers
            .get("anthropic-version")
            .and_then(|v| v.to_str().ok())
        {
            fwd_headers.push(("anthropic-version".to_string(), anth_ver.to_string()));
        }
        let (raw_status, content_type, server_hdr, rx_stream) = state
            .coordinator
            .tunnels
            .proxy_http(worker_id, upstream_path, fwd_headers, body)
            .await?;
        let status = StatusCode::from_u16(raw_status).unwrap_or(StatusCode::OK);
        return Ok((
            status,
            content_type,
            server_hdr,
            with_stream_idle_timeout(rx_stream, stream_idle_timeout),
        ));
    }

    let upstream_url = format!("{}{}", inference_base_url, upstream_path);
    let mut req_builder = state
        .http
        .post(&upstream_url)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body);

    if let Some(anth_ver) = client_headers.get("anthropic-version") {
        req_builder = req_builder.header("anthropic-version", anth_ver);
    }

    let header_timeout = state.coordinator.upstream_header_timeout();
    let up_resp = tokio::time::timeout(header_timeout, req_builder.send())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "timed out waiting {:.1}s for upstream worker response headers",
                header_timeout.as_secs_f64()
            )
        })??;
    let status = StatusCode::from_u16(up_resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let content_type = up_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let server_hdr = up_resp
        .headers()
        .get(header::SERVER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mapped = up_resp
        .bytes_stream()
        .map(|res| res.map_err(io::Error::other));
    Ok((
        status,
        content_type,
        server_hdr,
        with_stream_idle_timeout(mapped, stream_idle_timeout),
    ))
}

pub fn prepare_upstream_body(
    raw_bytes: Bytes,
    payload: &mut Value,
    base_model_id: &str,
    upstream_path: &str,
    is_streaming: bool,
) -> Bytes {
    let needs_model_rewrite = payload
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|m| m != base_model_id);
    let needs_include_usage = is_streaming && upstream_path == "/v1/chat/completions";

    if !needs_model_rewrite && !needs_include_usage {
        return raw_bytes;
    }

    let Some(root_obj) = payload.as_object_mut() else {
        return raw_bytes;
    };

    let mut mutated = false;
    if needs_model_rewrite {
        root_obj.insert(
            "model".to_string(),
            Value::String(base_model_id.to_string()),
        );
        mutated = true;
    }

    if needs_include_usage {
        match root_obj.get_mut("stream_options") {
            None | Some(Value::Null) => {
                root_obj.insert(
                    "stream_options".to_string(),
                    json!({ "include_usage": true }),
                );
                mutated = true;
            }
            Some(Value::Object(opts)) if !opts.contains_key("include_usage") => {
                opts.insert("include_usage".to_string(), Value::Bool(true));
                mutated = true;
            }
            _ => {}
        }
    }

    if mutated {
        serde_json::to_vec(payload)
            .map(Bytes::from)
            .unwrap_or(raw_bytes)
    } else {
        raw_bytes
    }
}

fn round_two_decimals(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        (value * 100.0).round() / 100.0
    } else {
        0.0
    }
}

fn extract_reported_prompt_tps(v: &Value) -> Option<f64> {
    v.pointer("/timings/prompt_per_second")
        .or_else(|| v.pointer("/usage/prompt_tokens_per_second"))
        .or_else(|| v.pointer("/usage/prompt_tok_per_sec"))
        .and_then(Value::as_f64)
        .filter(|&n| n.is_finite() && n > 0.0)
}

fn extract_reported_generation_tps(v: &Value) -> Option<f64> {
    v.pointer("/timings/predicted_per_second")
        .or_else(|| v.pointer("/usage/generation_tokens_per_second"))
        .or_else(|| v.pointer("/usage/completion_tokens_per_second"))
        .or_else(|| v.pointer("/usage/generation_tok_per_sec"))
        .and_then(Value::as_f64)
        .filter(|&n| n.is_finite() && n > 0.0)
}

fn extract_cached_tokens(v: &Value) -> Option<u64> {
    v.pointer("/usage/prompt_tokens_details/cached_tokens")
        .or_else(|| v.pointer("/timings/cache_n"))
        .or_else(|| v.pointer("/message/usage/cache_read_input_tokens"))
        .or_else(|| v.pointer("/usage/cache_read_input_tokens"))
        .and_then(Value::as_u64)
}

fn extract_system_fingerprint(v: &Value) -> Option<String> {
    v.get("system_fingerprint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[derive(Debug, Default)]
struct NonStreamingUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    cached_tokens: u32,
    prompt_tok_per_sec: f64,
    generation_tok_per_sec: f64,
    system_fingerprint: Option<String>,
}

fn extract_non_streaming_usage(resp_bytes: &[u8]) -> NonStreamingUsage {
    let Ok(v) = serde_json::from_slice::<Value>(resp_bytes) else {
        return NonStreamingUsage::default();
    };
    let prompt_tokens = v
        .pointer("/usage/prompt_tokens")
        .or_else(|| v.pointer("/usage/input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let completion_tokens = v
        .pointer("/usage/completion_tokens")
        .or_else(|| v.pointer("/usage/output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let cached_tokens = extract_cached_tokens(&v).unwrap_or(0) as u32;
    let prompt_tok_per_sec = extract_reported_prompt_tps(&v)
        .map(round_two_decimals)
        .unwrap_or(0.0);
    let generation_tok_per_sec = extract_reported_generation_tps(&v)
        .map(round_two_decimals)
        .unwrap_or(0.0);
    let system_fingerprint = extract_system_fingerprint(&v);
    NonStreamingUsage {
        prompt_tokens,
        completion_tokens,
        cached_tokens,
        prompt_tok_per_sec,
        generation_tok_per_sec,
        system_fingerprint,
    }
}

/// Non-buffering line-oriented SSE observer extracting token usage, cached tokens,
/// TTFT, and throughput across OpenAI `/v1/chat/completions` and Anthropic `/v1/messages` streams.
#[derive(Debug, Default)]
pub struct SseUsageObserver {
    line_buf: Vec<u8>,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub cached_tokens: u32,
    pub ttft_ms: Option<u64>,
    upstream_ttft_ms: Option<u64>,
    reported_prompt_tok_per_sec: Option<f64>,
    reported_generation_tok_per_sec: Option<f64>,
    pub system_fingerprint: Option<String>,
    /// Whether the reply came to its end: a finish reason, `[DONE]`, `message_stop` or an error.
    pub reached_end: bool,
}

const MAX_SSE_LINE_BYTES: usize = 256 * 1024;

impl SseUsageObserver {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn observe_chunk(&mut self, chunk: &[u8], elapsed_ms: u64) {
        self.observe_chunk_with_upstream(chunk, elapsed_ms, elapsed_ms);
    }

    pub fn observe_chunk_with_upstream(
        &mut self,
        chunk: &[u8],
        client_elapsed_ms: u64,
        upstream_elapsed_ms: u64,
    ) {
        self.line_buf.extend_from_slice(chunk);
        if self.line_buf.len() > MAX_SSE_LINE_BYTES && !self.line_buf.contains(&b'\n') {
            self.line_buf.clear();
            return;
        }

        while let Some(nl) = self.line_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.line_buf.drain(..=nl).collect();
            self.inspect_line(&line, client_elapsed_ms, upstream_elapsed_ms);
        }
    }

    #[cfg(test)]
    pub fn finish(&mut self, elapsed_ms: u64) {
        self.finish_with_upstream(elapsed_ms, elapsed_ms);
    }

    pub fn finish_with_upstream(&mut self, client_elapsed_ms: u64, upstream_elapsed_ms: u64) {
        if !self.line_buf.is_empty() {
            let trailing = std::mem::take(&mut self.line_buf);
            self.inspect_line(&trailing, client_elapsed_ms, upstream_elapsed_ms);
        }
    }

    pub fn resolved_speeds(&self, upstream_total_ms: u64) -> (f64, f64) {
        let prompt_tps = if let Some(reported) = self.reported_prompt_tok_per_sec {
            round_two_decimals(reported)
        } else if let Some(up_ttft_ms) = self.upstream_ttft_ms
            && up_ttft_ms > 0
        {
            let uncached = self.prompt_tokens.saturating_sub(self.cached_tokens);
            if uncached > 0 {
                round_two_decimals((uncached as f64) / (up_ttft_ms as f64 / 1000.0))
            } else {
                0.0
            }
        } else {
            0.0
        };

        let gen_tps = if let Some(reported) = self.reported_generation_tok_per_sec {
            round_two_decimals(reported)
        } else if let Some(up_ttft_ms) = self.upstream_ttft_ms {
            let gen_ms = upstream_total_ms.saturating_sub(up_ttft_ms);
            if self.completion_tokens > 1 && gen_ms > 0 {
                round_two_decimals(((self.completion_tokens - 1) as f64) / (gen_ms as f64 / 1000.0))
            } else {
                0.0
            }
        } else {
            0.0
        };

        (prompt_tps, gen_tps)
    }

    fn inspect_line(&mut self, raw_line: &[u8], client_elapsed_ms: u64, upstream_elapsed_ms: u64) {
        let Ok(text) = std::str::from_utf8(raw_line) else {
            return;
        };
        let trimmed = text.trim();
        let Some(rest) = trimmed.strip_prefix("data:") else {
            return;
        };
        let data_str = rest.trim();
        if data_str == "[DONE]" {
            self.reached_end = true;
        }

        let Ok(v) = serde_json::from_str::<Value>(data_str) else {
            return;
        };

        self.reached_end |= Self::event_ends_reply(&v);

        if self.ttft_ms.is_none() && Self::event_carries_token_or_tool_delta(&v) {
            self.ttft_ms = Some(client_elapsed_ms.max(1));
            self.upstream_ttft_ms = Some(upstream_elapsed_ms.max(1));
        }

        if self.system_fingerprint.is_none()
            && let Some(fp) = extract_system_fingerprint(&v)
        {
            self.system_fingerprint = Some(fp);
        }

        // OpenAI `/v1/chat/completions` usage block (`stream_options.include_usage`)
        if let Some(pt) = v.pointer("/usage/prompt_tokens").and_then(Value::as_u64) {
            self.prompt_tokens = pt as u32;
        }
        if let Some(ct) = v
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_u64)
        {
            self.completion_tokens = ct as u32;
        }

        // Anthropic `/v1/messages` usage blocks (`message_start` and `message_delta`)
        if let Some(it) = v
            .pointer("/message/usage/input_tokens")
            .or_else(|| v.pointer("/usage/input_tokens"))
            .and_then(Value::as_u64)
            && (it > 0 || self.prompt_tokens == 0)
        {
            self.prompt_tokens = it as u32;
        }
        if let Some(ot) = v
            .pointer("/usage/output_tokens")
            .or_else(|| v.pointer("/message/usage/output_tokens"))
            .and_then(Value::as_u64)
            && (ot > 0 || self.completion_tokens == 0)
        {
            self.completion_tokens = ot as u32;
        }

        if let Some(cached) = extract_cached_tokens(&v)
            && (cached > 0 || self.cached_tokens == 0)
        {
            self.cached_tokens = cached as u32;
        }

        if let Some(ptps) = extract_reported_prompt_tps(&v) {
            self.reported_prompt_tok_per_sec = Some(ptps);
        }
        if let Some(gtps) = extract_reported_generation_tps(&v) {
            self.reported_generation_tok_per_sec = Some(gtps);
        }
    }

    fn event_ends_reply(v: &Value) -> bool {
        let is_text = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        v.get("choices")
            .and_then(Value::as_array)
            .is_some_and(|all| all.iter().any(|one| is_text(one.get("finish_reason"))))
            || v.get("type").and_then(Value::as_str) == Some("message_stop")
            || v.get("error").is_some_and(|error| !error.is_null())
    }

    fn event_carries_token_or_tool_delta(v: &Value) -> bool {
        // OpenAI choices[].delta
        if let Some(choices) = v.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if let Some(delta) = choice.get("delta") {
                    if delta
                        .get("content")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        return true;
                    }
                    if delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        return true;
                    }
                    if delta
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| !arr.is_empty())
                    {
                        return true;
                    }
                }
            }
        }

        // Anthropic `/v1/messages` events
        match v.get("type").and_then(Value::as_str) {
            Some("content_block_delta") => {
                if let Some(delta) = v.get("delta")
                    && delta
                        .get("text")
                        .or_else(|| delta.get("thinking"))
                        .or_else(|| delta.get("partial_json"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                {
                    return true;
                }
            }
            Some("content_block_start") => {
                if v.pointer("/content_block/type").and_then(Value::as_str) == Some("tool_use") {
                    return true;
                }
                if v.pointer("/content_block/text")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                {
                    return true;
                }
            }
            _ => {}
        }

        false
    }
}

struct UsageEventSubmission {
    api_key_id: String,
    deployment_id: String,
    model_id: String,
    provider_id: Option<String>,
    worker_id: String,
    engine: Option<String>,
    engine_version: Option<String>,
    prompt_tokens: u32,
    completion_tokens: u32,
    cached_tokens: u32,
    prompt_tok_per_sec: f64,
    generation_tok_per_sec: f64,
    ttft_ms: u64,
    cold_start_ms: u64,
    total_latency_ms: u64,
}

/// Reports a request to the Control Plane, on its own, because the client must not wait for that.
fn record_usage_async(state: &PublicGatewayState, event: UsageEventSubmission) {
    let control_plane = &state.coordinator.control_plane;
    let report = control_plane
        .request(Method::POST, "/internal/usage")
        .json(&json!({
            "apiKeyId": event.api_key_id,
            "deploymentId": event.deployment_id,
            "modelId": event.model_id,
            "providerId": event.provider_id,
            "workerId": event.worker_id,
            "engine": event.engine,
            "engineVersion": event.engine_version,
            "promptTokens": event.prompt_tokens,
            "completionTokens": event.completion_tokens,
            "cachedTokens": event.cached_tokens,
            "promptTokPerSec": event.prompt_tok_per_sec,
            "generationTokPerSec": event.generation_tok_per_sec,
            "ttftMs": event.ttft_ms,
            "coldStartMs": event.cold_start_ms,
            "totalLatencyMs": event.total_latency_ms,
        }));
    tokio::spawn(async move {
        let answer = report.send().await.map_err(anyhow::Error::from);
        if let Err(err) = answer.and_then(successful) {
            warn!(
                error = %format!("{err:#}"),
                "the control plane has not taken the usage of a request"
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::post};
    use neargpu_protocol::{
        EngineKind, ModelEngineConfig, NodeRegistrationRequest, WorkerBootstrapPayload,
    };
    use tokio::{net::TcpListener, sync::oneshot};

    #[test]
    fn parses_valid_model_provider_selectors_and_rejects_malformed_inputs() {
        assert_eq!(parse_model_selector("qwen-coder"), Ok(("qwen-coder", None)));
        assert_eq!(
            parse_model_selector(" qwen-coder@mac-studio "),
            Ok(("qwen-coder", Some("mac-studio")))
        );
        assert!(parse_model_selector("").is_err());
        assert!(parse_model_selector("qwen-coder@").is_err());
        assert!(parse_model_selector("@mac-studio").is_err());
        assert!(parse_model_selector("qwen-coder@mac@extra").is_err());
    }

    #[test]
    fn injects_include_usage_only_for_openai_streaming_requests() {
        let raw = Bytes::from_static(br#"{"model":"qwen-coder","stream":true,"messages":[]}"#);
        let mut parsed: Value = serde_json::from_slice(&raw).unwrap();
        let out =
            prepare_upstream_body(raw, &mut parsed, "qwen-coder", "/v1/chat/completions", true);
        let updated: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            updated.pointer("/stream_options/include_usage"),
            Some(&Value::Bool(true))
        );

        // Anthropic /v1/messages stays untouched when model is already base modelId
        let anth_raw = Bytes::from_static(br#"{"model":"qwen-coder","stream":true,"messages":[]}"#);
        let mut anth_parsed: Value = serde_json::from_slice(&anth_raw).unwrap();
        let anth_out = prepare_upstream_body(
            anth_raw.clone(),
            &mut anth_parsed,
            "qwen-coder",
            "/v1/messages",
            true,
        );
        assert_eq!(anth_out, anth_raw);

        // Anthropic /v1/messages rewrites model@provider back to base modelId
        let anth_qual = Bytes::from_static(
            br#"{"model":"qwen-coder@mac-studio","stream":false,"messages":[]}"#,
        );
        let mut anth_qual_parsed: Value = serde_json::from_slice(&anth_qual).unwrap();
        let anth_qual_out = prepare_upstream_body(
            anth_qual,
            &mut anth_qual_parsed,
            "qwen-coder",
            "/v1/messages",
            false,
        );
        let anth_qual_json: Value = serde_json::from_slice(&anth_qual_out).unwrap();
        assert_eq!(
            anth_qual_json.get("model").and_then(Value::as_str),
            Some("qwen-coder")
        );
    }

    #[test]
    fn sse_observer_parses_split_chunk_openai_stream_and_ttft() {
        let mut obs = SseUsageObserver::new();
        // Chunk 1: comment + initial empty role delta (must NOT trigger TTFT) + partial next line
        obs.observe_chunk(
            b": keepalive\n\ndata: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\ndata: {\"choi",
            40,
        );
        assert_eq!(obs.ttft_ms, None);

        // Chunk 2: completes tool_calls delta (triggers TTFT at 115ms) + partial usage line
        obs.observe_chunk(
            b"ces\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"name\":\"read_file\"}}]}}]}\n\ndata: {\"choices\":[],\"usa",
            115,
        );
        assert_eq!(obs.ttft_ms, Some(115));

        // Chunk 3: completes usage line + [DONE] without trailing newline
        obs.observe_chunk(
            b"ge\":{\"prompt_tokens\":384,\"completion_tokens\":47}}\n\ndata: [DONE]",
            290,
        );
        obs.finish(295);

        assert_eq!(obs.prompt_tokens, 384);
        assert_eq!(obs.completion_tokens, 47);
        assert_eq!(obs.ttft_ms, Some(115));
    }

    #[test]
    fn sse_observer_parses_split_chunk_anthropic_messages_stream() {
        let mut obs = SseUsageObserver::new();
        obs.observe_chunk(
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":612,\"out",
            25,
        );
        obs.observe_chunk(
            b"put_tokens\":1}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n",
            88,
        );
        assert_eq!(obs.prompt_tokens, 612);
        assert_eq!(obs.ttft_ms, Some(88));

        obs.observe_chunk(
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":95}}",
            210,
        );
        obs.finish(212);

        assert_eq!(obs.prompt_tokens, 612);
        assert_eq!(obs.completion_tokens, 95);
        assert_eq!(obs.ttft_ms, Some(88));
    }

    #[tokio::test]
    async fn proxy_injects_include_usage_and_posts_streamed_metrics_to_control_plane() {
        let (usage_tx, usage_rx) = oneshot::channel::<Value>();
        let usage_tx = Arc::new(tokio::sync::Mutex::new(Some(usage_tx)));

        // Mock Control Plane: /internal/verify-key + /internal/usage
        let cp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cp_addr = cp_listener.local_addr().unwrap();
        let usage_tx_cp = Arc::clone(&usage_tx);
        let cp_app = Router::new()
            .route(
                "/internal/verify-key",
                post(|| async {
                    Json(json!({
                        "valid": true,
                        "keyId": "key-stream-test",
                        "allowedModels": ["qwen-coder"]
                    }))
                }),
            )
            .route(
                "/internal/usage",
                post(move |Json(body): Json<Value>| {
                    let tx_holder = Arc::clone(&usage_tx_cp);
                    async move {
                        if let Some(tx) = tx_holder.lock().await.take() {
                            let _ = tx.send(body);
                        }
                        (StatusCode::CREATED, Json(json!({ "id": "u-1" })))
                    }
                }),
            );
        let cp_srv = tokio::spawn(async move {
            let _ = axum::serve(cp_listener, cp_app).await;
        });

        // Mock upstream llama-server verifying `include_usage: true` was injected
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        let up_app = Router::new().route(
            "/v1/chat/completions",
            post(|Json(req): Json<Value>| async move {
                assert_eq!(
                    req.pointer("/stream_options/include_usage"),
                    Some(&Value::Bool(true))
                );
                let sse_body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"PONG\"}}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":77,\"completion_tokens\":12}}\n\n",
                    "data: [DONE]\n\n"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(sse_body))
                    .unwrap()
            }),
        );
        let up_srv = tokio::spawn(async move {
            let _ = axum::serve(up_listener, up_app).await;
        });

        let cp_url = format!("http://{cp_addr}");
        let coord = ScaleToZeroCoordinator::new(
            cp_url.clone(),
            "sec".to_string(),
            "http://127.0.0.1:8081".to_string(),
            "cluster-token".to_string(),
        );
        coord.seed_pending_join_for_test(
            "join-1".to_string(),
            WorkerBootstrapPayload {
                deployment_id: "dep-1".to_string(),
                model_id: "qwen-coder".to_string(),
                s3_uri: "s3://w/m.gguf".to_string(),
                s3_endpoint_url: None,
                s3_region: "us-east-1".to_string(),
                s3_access_key_id: None,
                s3_secret_access_key: None,
                engine: EngineKind::LlamaServer,
                vram_required_mb: 4096,
                engine_config: ModelEngineConfig {
                    context_length: 8192,
                    tool_call_grammar: true,
                    cache_reuse_tokens: 256,
                    speculative_decoding: None,
                    extra_args: vec![],
                },
                lora_adapters: vec![],
                gang: None,
                gateway_control_url: "http://127.0.0.1:8081".to_string(),
                join_token: "join-1".to_string(),
                worker_id: None,
                idle_timeout_sec: None,
                cluster_token: None,
            },
        );
        assert!(
            coord
                .register_node(NodeRegistrationRequest {
                    worker_id: "wrk-1".to_string(),
                    provider_instance_id: "i-1".to_string(),
                    deployment_id: "dep-1".to_string(),
                    model_id: "qwen-coder".to_string(),
                    inference_base_url: format!("http://{up_addr}"),
                    join_token: "join-1".to_string(),
                })
                .await
                .unwrap()
        );

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_state = PublicGatewayState::new(coord);
        let gw_app = Router::new()
            .route("/v1/chat/completions", post(handle_chat_completions))
            .with_state(gw_state);
        let gw_srv = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gw_app).await;
        });

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_test_stream")
            .json(&json!({
                "model": "qwen-coder",
                "stream": true,
                "messages": [{ "role": "user", "content": "Ping" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let text = resp.text().await.unwrap();
        assert!(text.contains("PONG"));

        let recorded = tokio::time::timeout(Duration::from_secs(3), usage_rx)
            .await
            .expect("timed out waiting for /internal/usage")
            .unwrap();
        assert_eq!(
            recorded.get("apiKeyId").and_then(Value::as_str),
            Some("key-stream-test")
        );
        assert_eq!(
            recorded.get("promptTokens").and_then(Value::as_u64),
            Some(77)
        );
        assert_eq!(
            recorded.get("completionTokens").and_then(Value::as_u64),
            Some(12)
        );
        assert!(recorded.get("ttftMs").and_then(Value::as_u64).unwrap_or(0) >= 1);

        gw_srv.abort();
        up_srv.abort();
        cp_srv.abort();
    }

    #[test]
    fn prepare_upstream_body_preserves_nested_tool_schema_key_ordering() {
        let raw = Bytes::from_static(
            br#"{"zebra_top":1,"model":"qwen-coder@mac-studio","stream":true,"tools":[{"type":"function","function":{"name":"edit_file","description":"Edit file","parameters":{"type":"object","properties":{"zebra":{"type":"string"},"beta":{"type":"number"},"alpha":{"type":"boolean"}},"required":["zebra","alpha"]}}}],"messages":[{"role":"user","content":"hi"}],"alpha_top":2}"#,
        );
        let mut parsed: Value = serde_json::from_slice(&raw).unwrap();
        let rewritten =
            prepare_upstream_body(raw, &mut parsed, "qwen-coder", "/v1/chat/completions", true);
        let out_str = std::str::from_utf8(&rewritten).unwrap();

        assert!(out_str.contains(r#""model":"qwen-coder""#));
        assert!(out_str.contains(r#""stream_options":{"include_usage":true}"#));

        let idx_zebra_top = out_str.find(r#""zebra_top""#).unwrap();
        let idx_alpha_top = out_str.find(r#""alpha_top""#).unwrap();
        assert!(idx_zebra_top < idx_alpha_top);

        let idx_zebra_prop = out_str.find(r#""zebra":"#).unwrap();
        let idx_beta_prop = out_str.find(r#""beta":"#).unwrap();
        let idx_alpha_prop = out_str.find(r#""alpha":"#).unwrap();
        assert!(idx_zebra_prop < idx_beta_prop);
        assert!(idx_beta_prop < idx_alpha_prop);

        let idx_name = out_str.find(r#""name":"edit_file""#).unwrap();
        let idx_desc = out_str.find(r#""description":"Edit file""#).unwrap();
        let idx_params = out_str.find(r#""parameters":"#).unwrap();
        assert!(idx_name < idx_desc);
        assert!(idx_desc < idx_params);
    }

    #[tokio::test]
    async fn proxy_allows_multi_chunk_stream_past_idle_window_and_terminates_stalled_stream() {
        let cp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cp_addr = cp_listener.local_addr().unwrap();
        let cp_app = Router::new()
            .route(
                "/internal/verify-key",
                post(|| async {
                    Json(json!({
                        "valid": true,
                        "keyId": "key-timeout-test",
                        "allowedModels": ["qwen-coder"]
                    }))
                }),
            )
            .route(
                "/internal/usage",
                post(|| async { (StatusCode::CREATED, Json(json!({ "id": "u-timeout" }))) }),
            );
        let cp_srv = tokio::spawn(async move {
            let _ = axum::serve(cp_listener, cp_app).await;
        });

        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        let up_app = Router::new().route(
            "/v1/chat/completions",
            post(|Json(req): Json<Value>| async move {
                let mode = req
                    .pointer("/messages/0/content")
                    .and_then(Value::as_str)
                    .unwrap_or("steady")
                    .to_string();
                let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(8);
                tokio::spawn(async move {
                    if mode == "steady" {
                        // 4 chunks spaced 85ms apart (~340ms total > 200ms per-chunk silence limit)
                        for idx in 0..4 {
                            tokio::time::sleep(Duration::from_millis(85)).await;
                            let line = format!(
                                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok{idx}\"}}}}]}}\n\n"
                            );
                            if tx.send(Ok(Bytes::from(line))).await.is_err() {
                                return;
                            }
                        }
                        let _ = tx.send(Ok(Bytes::from_static(b"data: [DONE]\n\n"))).await;
                    } else {
                        let _ = tx
                            .send(Ok(Bytes::from_static(
                                b"data: {\"choices\":[{\"delta\":{\"content\":\"start\"}}]}\n\n",
                            )))
                            .await;
                        tokio::time::sleep(Duration::from_millis(650)).await;
                    }
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(ReceiverStream::new(rx)))
                    .unwrap()
            }),
        );
        let up_srv = tokio::spawn(async move {
            let _ = axum::serve(up_listener, up_app).await;
        });

        let cp_url = format!("http://{cp_addr}");
        let coord = ScaleToZeroCoordinator::new(
            cp_url.clone(),
            "sec".to_string(),
            "http://127.0.0.1:8081".to_string(),
            "cluster-token".to_string(),
        );
        coord.set_upstream_timeouts_for_test(Duration::from_secs(2), Duration::from_millis(200));
        coord.seed_pending_join_for_test(
            "join-timeout".to_string(),
            WorkerBootstrapPayload {
                deployment_id: "dep-timeout".to_string(),
                model_id: "qwen-coder".to_string(),
                s3_uri: "s3://w/m.gguf".to_string(),
                s3_endpoint_url: None,
                s3_region: "us-east-1".to_string(),
                s3_access_key_id: None,
                s3_secret_access_key: None,
                engine: EngineKind::LlamaServer,
                vram_required_mb: 4096,
                engine_config: ModelEngineConfig {
                    context_length: 8192,
                    tool_call_grammar: true,
                    cache_reuse_tokens: 256,
                    speculative_decoding: None,
                    extra_args: vec![],
                },
                lora_adapters: vec![],
                gang: None,
                gateway_control_url: "http://127.0.0.1:8081".to_string(),
                join_token: "join-timeout".to_string(),
                worker_id: None,
                idle_timeout_sec: None,
                cluster_token: None,
            },
        );
        assert!(
            coord
                .register_node(NodeRegistrationRequest {
                    worker_id: "wrk-timeout-1".to_string(),
                    provider_instance_id: "i-timeout-1".to_string(),
                    deployment_id: "dep-timeout".to_string(),
                    model_id: "qwen-coder".to_string(),
                    inference_base_url: format!("http://{up_addr}"),
                    join_token: "join-timeout".to_string(),
                })
                .await
                .unwrap()
        );

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_state = PublicGatewayState::new(Arc::clone(&coord));
        let gw_app = Router::new()
            .route("/v1/chat/completions", post(handle_chat_completions))
            .with_state(gw_state);
        let gw_srv = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gw_app).await;
        });

        let client = reqwest::Client::new();

        // 1. Steady stream exceeds 200ms per-chunk window in total wall-clock time yet succeeds completely
        let steady_resp = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_timeout")
            .json(&json!({
                "model": "qwen-coder",
                "stream": true,
                "messages": [{ "role": "user", "content": "steady" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(steady_resp.status(), reqwest::StatusCode::OK);
        let steady_text = steady_resp.text().await.unwrap();
        assert!(steady_text.contains("tok3"));
        assert!(steady_text.ends_with("data: [DONE]\n\n"));

        // 2. Stalled stream ends once silence exceeds 200ms and releases worker in_flight lease
        let stalled_started = Instant::now();
        let stalled_resp = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_timeout")
            .json(&json!({
                "model": "qwen-coder",
                "stream": true,
                "messages": [{ "role": "user", "content": "stall" }]
            }))
            .send()
            .await
            .unwrap();
        let stalled_text = stalled_resp.text().await.unwrap();
        assert!(stalled_text.contains("start"));
        assert!(!stalled_text.contains("[DONE]"));
        assert!(stalled_text.contains("the reply broke off: upstream response stream stalled"));
        assert!(
            stalled_started.elapsed() < Duration::from_millis(580),
            "expected stalled stream to terminate around 200ms silence threshold"
        );

        for _ in 0..20 {
            if coord.fleet_snapshot().await[0].in_flight == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(coord.fleet_snapshot().await[0].in_flight, 0);

        gw_srv.abort();
        up_srv.abort();
        cp_srv.abort();
    }

    #[test]
    fn sse_observer_extracts_cached_tokens_engine_timings_and_stream_fallback_speeds() {
        // 1. Engine-reported timings + OpenAI prompt_tokens_details.cached_tokens + system_fingerprint
        let mut obs = SseUsageObserver::new();
        obs.observe_chunk_with_upstream(
            b"data: {\"system_fingerprint\":\"b13597-metal\",\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n",
            1250,
            50,
        );
        obs.observe_chunk_with_upstream(
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":41,\"prompt_tokens_details\":{\"cached_tokens\":800}},\"timings\":{\"prompt_per_second\":2450.75,\"predicted_per_second\":82.4}}\n\ndata: [DONE]\n\n",
            1750,
            550,
        );
        obs.finish_with_upstream(1750, 550);
        assert_eq!(obs.ttft_ms, Some(1250));
        assert_eq!(obs.cached_tokens, 800);
        assert_eq!(obs.system_fingerprint.as_deref(), Some("b13597-metal"));
        assert_eq!(obs.resolved_speeds(550), (2450.75, 82.4));

        // 2. Stream-window fallback speeds + Anthropic cache_read_input_tokens preserved across message_delta
        let mut anth = SseUsageObserver::new();
        anth.observe_chunk_with_upstream(
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":500,\"cache_read_input_tokens\":300}}}\n\n",
            40,
            40,
        );
        anth.observe_chunk_with_upstream(
            b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"A\"}}\n\n",
            100,
            100,
        );
        anth.observe_chunk_with_upstream(
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":21}}\n\n",
            600,
            600,
        );
        anth.finish_with_upstream(600, 600);
        assert_eq!(anth.cached_tokens, 300);
        // Uncached prompt = 500 - 300 = 200 tokens over 0.1s -> 2000 tok/s;
        // Generation = (21 - 1) = 20 tokens over (600 - 100)ms = 0.5s -> 40 tok/s
        assert_eq!(anth.resolved_speeds(600), (2000.0, 40.0));

        // 3. Fully cached prompt without engine timings avoids dividing by cache-lookup time
        let mut full_cache = SseUsageObserver::new();
        full_cache.observe_chunk_with_upstream(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":400,\"completion_tokens\":11,\"prompt_tokens_details\":{\"cached_tokens\":400}}}\n\n",
            20,
            20,
        );
        full_cache.finish_with_upstream(220, 220);
        assert_eq!(full_cache.resolved_speeds(220), (0.0, 50.0));
    }

    #[tokio::test]
    async fn proxy_records_engine_cached_tokens_speeds_and_zero_non_streaming_ttft() {
        let (usage_tx, mut usage_rx) = mpsc::unbounded_channel::<Value>();

        let cp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cp_addr = cp_listener.local_addr().unwrap();
        let usage_tx_cp = usage_tx.clone();
        let cp_app = Router::new()
            .route(
                "/internal/verify-key",
                post(|| async {
                    Json(json!({
                        "valid": true,
                        "keyId": "key-telemetry-test",
                        "allowedModels": ["qwen-coder"]
                    }))
                }),
            )
            .route(
                "/internal/usage",
                post(move |Json(body): Json<Value>| {
                    let tx = usage_tx_cp.clone();
                    async move {
                        let _ = tx.send(body);
                        (StatusCode::CREATED, Json(json!({ "id": "u-1" })))
                    }
                }),
            );
        let cp_srv = tokio::spawn(async move {
            let _ = axum::serve(cp_listener, cp_app).await;
        });

        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        let up_app = Router::new().route(
            "/v1/chat/completions",
            post(|Json(req): Json<Value>| async move {
                if req.get("stream").and_then(Value::as_bool) == Some(true) {
                    let sse = concat!(
                        "data: {\"system_fingerprint\":\"b13597\",\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":256,\"completion_tokens\":16,\"prompt_tokens_details\":{\"cached_tokens\":192}},\"timings\":{\"prompt_per_second\":1920.5,\"predicted_per_second\":68.25}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                } else {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::SERVER, "splash/0.4.2")
                        .body(Body::from(
                            json!({
                                "choices": [{ "message": { "role": "assistant", "content": "OK" } }],
                                "usage": {
                                    "prompt_tokens": 120,
                                    "completion_tokens": 10,
                                    "prompt_tokens_details": { "cached_tokens": 60 }
                                },
                                "timings": {
                                    "prompt_per_second": 1500.0,
                                    "predicted_per_second": 75.0
                                }
                            })
                            .to_string(),
                        ))
                        .unwrap()
                }
            }),
        );
        let up_srv = tokio::spawn(async move {
            let _ = axum::serve(up_listener, up_app).await;
        });

        let cp_url = format!("http://{cp_addr}");
        let coord = ScaleToZeroCoordinator::new(
            cp_url.clone(),
            "sec".to_string(),
            "http://127.0.0.1:8081".to_string(),
            "cluster-token".to_string(),
        );
        coord.seed_pending_join_for_test(
            "join-tel".to_string(),
            WorkerBootstrapPayload {
                deployment_id: "dep-tel".to_string(),
                model_id: "qwen-coder".to_string(),
                s3_uri: "s3://w/m.gguf".to_string(),
                s3_endpoint_url: None,
                s3_region: "us-east-1".to_string(),
                s3_access_key_id: None,
                s3_secret_access_key: None,
                engine: EngineKind::Splash,
                vram_required_mb: 4096,
                engine_config: ModelEngineConfig {
                    context_length: 32768,
                    tool_call_grammar: true,
                    cache_reuse_tokens: 256,
                    speculative_decoding: None,
                    extra_args: vec![],
                },
                lora_adapters: vec![],
                gang: None,
                gateway_control_url: "http://127.0.0.1:8081".to_string(),
                join_token: "join-tel".to_string(),
                worker_id: None,
                idle_timeout_sec: None,
                cluster_token: None,
            },
        );
        assert!(
            coord
                .register_node(NodeRegistrationRequest {
                    worker_id: "wrk-tel".to_string(),
                    provider_instance_id: "i-tel".to_string(),
                    deployment_id: "dep-tel".to_string(),
                    model_id: "qwen-coder".to_string(),
                    inference_base_url: format!("http://{up_addr}"),
                    join_token: "join-tel".to_string(),
                })
                .await
                .unwrap()
        );

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_state = PublicGatewayState::new(coord);
        let gw_app = Router::new()
            .route("/v1/chat/completions", post(handle_chat_completions))
            .with_state(gw_state);
        let gw_srv = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gw_app).await;
        });

        let client = reqwest::Client::new();

        // Streaming call
        let s_resp = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_tel")
            .json(&json!({ "model": "qwen-coder", "stream": true, "messages": [] }))
            .send()
            .await
            .unwrap();
        assert_eq!(s_resp.status(), reqwest::StatusCode::OK);
        let _ = s_resp.text().await.unwrap();

        let ev_stream = tokio::time::timeout(Duration::from_secs(3), usage_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev_stream.get("engine").and_then(Value::as_str),
            Some("splash")
        );
        assert_eq!(
            ev_stream.get("engineVersion").and_then(Value::as_str),
            Some("b13597")
        );
        assert!(
            ev_stream
                .get("providerId")
                .and_then(Value::as_str)
                .is_some()
        );
        assert_eq!(
            ev_stream.get("cachedTokens").and_then(Value::as_u64),
            Some(192)
        );
        assert_eq!(
            ev_stream.get("promptTokPerSec").and_then(Value::as_f64),
            Some(1920.5)
        );
        assert_eq!(
            ev_stream.get("generationTokPerSec").and_then(Value::as_f64),
            Some(68.25)
        );
        assert!(ev_stream.get("ttftMs").and_then(Value::as_u64).unwrap_or(0) >= 1);

        // Non-streaming call records ttftMs == 0 and captures Server header as engineVersion fallback
        let ns_resp = client
            .post(format!("http://{gw_addr}/v1/chat/completions"))
            .header("authorization", "Bearer ngpu_sk_tel")
            .json(&json!({ "model": "qwen-coder", "stream": false, "messages": [] }))
            .send()
            .await
            .unwrap();
        assert_eq!(ns_resp.status(), reqwest::StatusCode::OK);
        let _ = ns_resp.text().await.unwrap();

        let ev_non_stream = tokio::time::timeout(Duration::from_secs(3), usage_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev_non_stream.get("ttftMs").and_then(Value::as_u64), Some(0));
        assert_eq!(
            ev_non_stream.get("engine").and_then(Value::as_str),
            Some("splash")
        );
        assert_eq!(
            ev_non_stream.get("engineVersion").and_then(Value::as_str),
            Some("splash/0.4.2")
        );
        assert_eq!(
            ev_non_stream.get("cachedTokens").and_then(Value::as_u64),
            Some(60)
        );
        assert_eq!(
            ev_non_stream.get("promptTokPerSec").and_then(Value::as_f64),
            Some(1500.0)
        );
        assert_eq!(
            ev_non_stream
                .get("generationTokPerSec")
                .and_then(Value::as_f64),
            Some(75.0)
        );

        gw_srv.abort();
        up_srv.abort();
        cp_srv.abort();
    }
}
