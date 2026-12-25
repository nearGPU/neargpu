# Spec Delta

## ADDED Requirements

### Requirement: Per-Chunk Stream Silence Timeout and Configurable Startup Budgets
The gateway SHALL enforce a configurable response-header timeout and a per-chunk stream silence timeout (`UPSTREAM_STREAM_IDLE_TIMEOUT_SEC`, defaulting to `300` seconds of inactivity between chunks) rather than capping total wall-clock stream duration at 300 seconds, and SHALL allow configuring cold-start acquisition, standby engine spawn, and engine stop timeouts via environment variables.

#### Scenario: Long-running streaming response continues past five minutes while chunks arrive
- **WHEN** an inference stream actively emits SSE chunks for longer than the per-chunk silence threshold without stalling between chunks
- **THEN** the gateway SHALL continue streaming the complete response to the client without terminating the request at total wall-clock timeout

#### Scenario: Stalled upstream stream fails once silence exceeds idle threshold
- **WHEN** an active upstream response stream emits no bytes for longer than `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC`
- **THEN** the gateway SHALL terminate the stalled upstream stream cleanly and release the worker lease

### Requirement: Tunnel Request Cancellation, Key-Order Preservation, and Turn-Stable Prefix Hashing
The gateway SHALL send a `CancelHttpRequest` control frame over `/internal/tunnel` whenever a client disconnects or aborts an in-flight tunnelled stream before completion, SHALL preserve the client's original JSON object key ordering when rewriting `model` or injecting `stream_options.include_usage`, and SHALL compute identical sticky `prefix_hash` digests across turn 1 and subsequent turns for both OpenAI-format and Anthropic-format (`system` + `messages`) conversations.

#### Scenario: Aborting an in-flight tunnelled stream when the client disconnects
- **WHEN** a client disconnects mid-stream during a `tunnel://<worker_id>` `/v1/chat/completions` or `/v1/messages` response
- **THEN** the gateway SHALL immediately transmit `CancelHttpRequest` for that `stream_id` to the worker tunnel and decrement the worker's `in_flight` lease count

#### Scenario: Preserving tool-schema JSON key order and turn-1-to-turn-2 Anthropic prefix affinity
- **WHEN** the gateway injects `stream_options.include_usage` into a request containing nested `tools` schemas, or hashes turn 1 (`[user]`) and turn 2 (`[user, assistant, user]`) of an Anthropic `/v1/messages` conversation sharing `system` and `tools`
- **THEN** all existing JSON object keys SHALL remain in their original client order and turn 1 and turn 2 SHALL produce the same `prefix_hash`

### Requirement: Authoritative Cloud Provider Instance ID Preservation
When `ComputeProvider::spawn` launches a cloud worker for a one-time `join_token`, the gateway SHALL record the provider-returned `instance_id` as the authoritative `provider_instance_id` on the registered `WarmWorker` and persisted `worker_leases` row (overriding any synthetic worker-generated `local-*` fallback ID across both `/internal/nodes/register` and `EphemeralHello` tunnel registrations).

#### Scenario: Idle reaper terminates a tunnelled cloud GPU pod using the provider's real instance ID
- **WHEN** a cloud provider spawns instance `pod_real_123` and the container registers over `/internal/tunnel` (`WORKER_USE_TUNNEL=1`) without knowing its external pod ID
- **THEN** the gateway SHALL persist `providerInstanceId: "pod_real_123"` in `worker_leases` and pass `"pod_real_123"` to `ComputeProvider::terminate` once `idle_timeout_sec` elapses
