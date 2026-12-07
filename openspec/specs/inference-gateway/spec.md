# neargpu-gateway Specification

## Purpose
Serves as the high-performance Rust HTTP/SSE data plane in front of ephemeral GPU workers, handling cached API key authentication, single-flight scale-up from zero with SSE keepalives, prefix-hash sticky KV-cache routing, and automatic idle scale-to-zero for open-source coding harnesses.

## Requirements

### Requirement: Multi-Protocol Inference Ingress and Cached Auth
The gateway SHALL expose `GET /v1/models`, `POST /v1/chat/completions`, `POST /v1/messages`, and `POST /v1/messages/count_tokens`, authenticating `Authorization: Bearer` and `x-api-key` headers against the control plane with in-memory TTL caching and enforcing per-key `allowedModels`.

#### Scenario: Rejecting unauthorized requests at the gateway edge
- **WHEN** a client requests `GET /v1/models` or `POST /v1/chat/completions` without a valid API key
- **THEN** the gateway SHALL return HTTP `401 Unauthorized` without triggering worker provisioning

### Requirement: Single-Flight Scale-from-Zero with SSE Keepalives
When an inference request targets a model with zero active workers, the gateway SHALL trigger at most one concurrent provisioning workflow per model (`single-flight`) and hold incoming requests until a worker registers ready; for streaming requests (`stream: true`), the gateway SHALL immediately open `text/event-stream` and emit `: keepalive` comment frames while waiting.

#### Scenario: Streaming tool-call request wakes a scaled-to-zero model
- **WHEN** an open-source coding harness sends `POST /v1/chat/completions` with `stream: true` and `tools` while zero workers are active
- **THEN** the gateway SHALL emit `: keepalive` SSE comments during worker startup, proxy the streamed tool-call deltas once the worker registers ready, and record cold-start latency asynchronously

### Requirement: Prefix-Hash Sticky Routing and Idle Scale-to-Zero
The gateway SHALL hash conversation prefixes (`tools`, `system`, and initial messages) to route multi-turn agent requests stickily to warm workers, track active in-flight leases via RAII drop guards, and invoke `ComputeProvider::terminate` once `in_flight == 0` for longer than `idle_timeout_sec`.

#### Scenario: Idle worker scales back to zero after timeout
- **WHEN** a warm worker has zero in-flight requests for longer than `idle_timeout_sec`
- **THEN** the idle reaper SHALL remove the worker from the routing pool and terminate the underlying provider instance

### Requirement: Authenticated Remote Worker Control Plane
The gateway SHALL advertise a configurable `GATEWAY_PUBLIC_CONTROL_URL` in worker bootstrap payloads and expose authenticated `/internal/bootstrap/{join_token}`, `/internal/nodes/register`, and `/internal/nodes/heartbeat` routes protected by a shared cluster token and one-time `join_token` verification so remote cloud GPU workers can register over public HTTPS.

#### Scenario: Remote GPU worker registers over public ingress with valid tokens
- **WHEN** a remote `neargpu-node-agent` posts `NodeRegistrationRequest` to `GATEWAY_PUBLIC_CONTROL_URL` carrying a valid `x-cluster-token` header and matching one-time `join_token`
- **THEN** the gateway SHALL accept the worker into the routing pool and consume the one-time `join_token`

#### Scenario: Rejecting remote worker registration without valid cluster token
- **WHEN** a client posts to `/internal/nodes/register` on public ingress with a missing or invalid `x-cluster-token` when `GATEWAY_CLUSTER_TOKEN` is configured
- **THEN** the gateway SHALL reject the request with HTTP `401 Unauthorized`

### Requirement: Streaming SSE Token and TTFT Telemetry
For streamed responses (`stream: true`) on `/v1/chat/completions` and `/v1/messages`, the gateway SHALL ensure upstream usage reporting is enabled, inspect SSE `data:` chunks in flight without buffering the full stream, extract `promptTokens`, `completionTokens`, and `ttftMs` (elapsed milliseconds until the first token or tool-call delta), and post those metrics to `/internal/usage`.

#### Scenario: Extracting usage and TTFT from an OpenAI streaming chat completion
- **WHEN** a coding harness sends `POST /v1/chat/completions` with `stream: true` without specifying `stream_options`
- **THEN** the gateway SHALL inject `stream_options.include_usage = true` upstream, stream chunks directly to the client, and record non-zero `promptTokens`, `completionTokens`, and `ttftMs` in `/internal/usage` once the stream finishes

#### Scenario: Extracting usage from an Anthropic Messages SSE stream
- **WHEN** a client sends `POST /v1/messages` with `stream: true`
- **THEN** the gateway SHALL parse `input_tokens` from `message_start` and `output_tokens` from `message_delta` SSE frames and record them alongside `ttftMs` in `/internal/usage`
