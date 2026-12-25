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

fn extract_provider_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-ngpu-provider")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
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

    let models_fut = state
        .http
        .get(format!("{}/api/v1/models", state.control_plane_url))
        .send();
    let deps_fut = state
        .http
        .get(format!("{}/api/v1/deployments", state.control_plane_url))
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
            warn!(error = %err, "auth verification failed");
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

    let target_provider = inline_provider
        .or_else(|| extract_provider_header(&headers))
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
            let mut sse_observer = SseUsageObserver::new();
            match dispatch_upstream_request(
                &state_bg,
                &lease.worker.inference_base_url,
                upstream_path,
                &headers,
                upstream_body,
            )
            .await
            {
                Ok((_status, _ct, mut byte_stream)) => {
                    while let Some(chunk_res) = byte_stream.next().await {
                        match chunk_res {
                            Ok(chunk) => {
                                sse_observer.observe_chunk(
                                    &chunk,
                                    request_start.elapsed().as_millis() as u64,
                                );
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
            sse_observer.finish(request_start.elapsed().as_millis() as u64);

            record_usage_async(
                &state_bg,
                key_id,
                lease.worker.deployment_id.clone(),
                model_id.clone(),
                lease.worker.worker_id.clone(),
                sse_observer.prompt_tokens,
                sse_observer.completion_tokens,
                sse_observer.ttft_ms.unwrap_or(0),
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
    let lease = match state
        .coordinator
        .acquire_worker_for_target(&model_id, target_provider.as_deref(), prefix_hash)
        .await
    {
        Ok(l) => l,
        Err(err) => return json_error(StatusCode::SERVICE_UNAVAILABLE, err.to_string()),
    };

    let cold_start_ms = lease.cold_start_ms;
    let (status, content_type, mut byte_stream) = match dispatch_upstream_request(
        &state,
        &lease.worker.inference_base_url,
        upstream_path,
        &headers,
        upstream_body,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => return json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    };

    if is_streaming {
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
        let state_bg = state.clone();
        let key_id = caller.key_id;

        tokio::spawn(async move {
            let mut sse_observer = SseUsageObserver::new();
            while let Some(chunk_res) = byte_stream.next().await {
                if let Ok(chunk) = chunk_res {
                    sse_observer.observe_chunk(&chunk, request_start.elapsed().as_millis() as u64);
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                } else {
                    break;
                }
            }
            sse_observer.finish(request_start.elapsed().as_millis() as u64);

            record_usage_async(
                &state_bg,
                key_id,
                lease.worker.deployment_id.clone(),
                model_id.clone(),
                lease.worker.worker_id.clone(),
                sse_observer.prompt_tokens,
                sse_observer.completion_tokens,
                sse_observer.ttft_ms.unwrap_or(0),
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

    // Non-streaming JSON response: collect body bytes from unified stream before releasing worker lease
    let mut collected = BytesMut::new();
    while let Some(chunk_res) = byte_stream.next().await {
        match chunk_res {
            Ok(chunk) => collected.extend_from_slice(&chunk),
            Err(err) => return json_error(StatusCode::BAD_GATEWAY, err.to_string()),
        }
    }
    let resp_bytes = collected.freeze();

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

    let total_latency_ms = request_start.elapsed().as_millis() as u64;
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
        total_latency_ms.max(1),
        cold_start_ms,
        total_latency_ms,
    );
    drop(lease);

    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(resp_bytes))
        .unwrap()
}

pub type BoxedByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send>>;

async fn dispatch_upstream_request(
    state: &PublicGatewayState,
    inference_base_url: &str,
    upstream_path: &str,
    client_headers: &HeaderMap,
    body: Bytes,
) -> anyhow::Result<(StatusCode, String, BoxedByteStream)> {
    if let Some(worker_id) = inference_base_url.strip_prefix("tunnel://") {
        let mut fwd_headers = vec![("content-type".to_string(), "application/json".to_string())];
        if let Some(anth_ver) = client_headers
            .get("anthropic-version")
            .and_then(|v| v.to_str().ok())
        {
            fwd_headers.push(("anthropic-version".to_string(), anth_ver.to_string()));
        }
        let (raw_status, content_type, rx_stream) = state
            .coordinator
            .tunnels
            .proxy_http(worker_id, upstream_path, fwd_headers, body)
            .await?;
        let status = StatusCode::from_u16(raw_status).unwrap_or(StatusCode::OK);
        return Ok((status, content_type, Box::pin(rx_stream)));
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

    let up_resp = req_builder.send().await?;
    let status = StatusCode::from_u16(up_resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let content_type = up_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let mapped = up_resp
        .bytes_stream()
        .map(|res| res.map_err(io::Error::other));
    Ok((status, content_type, Box::pin(mapped)))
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

/// Non-buffering line-oriented SSE observer extracting token usage and TTFT
/// across OpenAI `/v1/chat/completions` and Anthropic `/v1/messages` streams.
#[derive(Debug, Default)]
pub struct SseUsageObserver {
    line_buf: Vec<u8>,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub ttft_ms: Option<u64>,
}

const MAX_SSE_LINE_BYTES: usize = 256 * 1024;

impl SseUsageObserver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe_chunk(&mut self, chunk: &[u8], elapsed_ms: u64) {
        self.line_buf.extend_from_slice(chunk);
        if self.line_buf.len() > MAX_SSE_LINE_BYTES && !self.line_buf.contains(&b'\n') {
            self.line_buf.clear();
            return;
        }

        while let Some(nl) = self.line_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.line_buf.drain(..=nl).collect();
            self.inspect_line(&line, elapsed_ms);
        }
    }

    pub fn finish(&mut self, elapsed_ms: u64) {
        if !self.line_buf.is_empty() {
            let trailing = std::mem::take(&mut self.line_buf);
            self.inspect_line(&trailing, elapsed_ms);
        }
    }

    fn inspect_line(&mut self, raw_line: &[u8], elapsed_ms: u64) {
        let Ok(text) = std::str::from_utf8(raw_line) else {
            return;
        };
        let trimmed = text.trim();
        let Some(rest) = trimmed.strip_prefix("data:") else {
            return;
        };
        let data_str = rest.trim();
        if data_str.is_empty() || data_str == "[DONE]" {
            return;
        }

        let Ok(v) = serde_json::from_str::<Value>(data_str) else {
            return;
        };

        if self.ttft_ms.is_none() && Self::event_carries_token_or_tool_delta(&v) {
            self.ttft_ms = Some(elapsed_ms.max(1));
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

#[allow(clippy::too_many_arguments)]
fn record_usage_async(
    state: &PublicGatewayState,
    api_key_id: String,
    deployment_id: String,
    model_id: String,
    worker_id: String,
    prompt_tokens: u32,
    completion_tokens: u32,
    ttft_ms: u64,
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
                "ttftMs": ttft_ms,
                "coldStartMs": cold_start_ms,
                "totalLatencyMs": total_latency_ms,
            }))
            .send()
            .await;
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
            None,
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
        let gw_state = PublicGatewayState {
            auth: Arc::new(AuthVerifier::new(cp_url.clone(), "sec".to_string())),
            coordinator: coord,
            http: reqwest::Client::new(),
            control_plane_url: cp_url,
            internal_secret: "sec".to_string(),
        };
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
}
