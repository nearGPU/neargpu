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
The gateway SHALL advertise a configurable `GATEWAY_PUBLIC_CONTROL_URL` in worker bootstrap payloads and expose `/internal/bootstrap/{join_token}`, `/internal/nodes/register`, and `/internal/nodes/heartbeat` over public HTTPS, protected by a shared cluster token and one-time `join_token` verification. While `GATEWAY_CLUSTER_TOKEN` is unset or blank, the gateway SHALL NOT start, and its error SHALL name the variable.

#### Scenario: Remote GPU worker registers over public ingress with valid tokens
- **WHEN** a remote `neargpu-node-agent` posts `NodeRegistrationRequest` to `GATEWAY_PUBLIC_CONTROL_URL` carrying a valid `x-cluster-token` header and matching one-time `join_token`
- **THEN** the gateway SHALL accept the worker into the routing pool and consume the one-time `join_token`

#### Scenario: Rejecting remote worker registration without valid cluster token
- **WHEN** a client posts to `/internal/nodes/register` on public ingress with a missing or invalid `x-cluster-token`
- **THEN** the gateway SHALL reject the request with HTTP `401 Unauthorized`

#### Scenario: Refusing to start without a cluster token
- **WHEN** the gateway is started while `GATEWAY_CLUSTER_TOKEN` is unset, empty or only whitespace
- **THEN** it SHALL exit with an error that names `GATEWAY_CLUSTER_TOKEN`, without listening on any address

### Requirement: Streaming SSE Token and TTFT Telemetry
For streamed responses (`stream: true`) on `/v1/chat/completions` and `/v1/messages`, the gateway SHALL ensure upstream usage reporting is enabled, inspect SSE `data:` chunks in flight without buffering the full stream, extract `promptTokens`, `completionTokens`, and `ttftMs` (elapsed milliseconds until the first token or tool-call delta), and post those metrics to `/internal/usage`.

#### Scenario: Extracting usage and TTFT from an OpenAI streaming chat completion
- **WHEN** a coding harness sends `POST /v1/chat/completions` with `stream: true` without specifying `stream_options`
- **THEN** the gateway SHALL inject `stream_options.include_usage = true` upstream, stream chunks directly to the client, and record non-zero `promptTokens`, `completionTokens`, and `ttftMs` in `/internal/usage` once the stream finishes

#### Scenario: Extracting usage from an Anthropic Messages SSE stream
- **WHEN** a client sends `POST /v1/messages` with `stream: true`
- **THEN** the gateway SHALL parse `input_tokens` from `message_start` and `output_tokens` from `message_delta` SSE frames and record them alongside `ttftMs` in `/internal/usage`

### Requirement: Reverse WebSocket Worker Tunnel Termination and Multiplexing
The gateway SHALL expose `GET /internal/tunnel` (authenticated by `x-cluster-token`) to accept outbound WebSocket connections from standby or NAT-isolated GPU workers, maintain periodic keepalives, dispatch `spawn` and `stop` control frames, and proxy both JSON and streaming SSE `/v1/*` inference requests over `tunnel://<worker_id>` sessions without opening inbound ports on workers.

#### Scenario: Proxying a streaming completion over a worker WebSocket tunnel
- **WHEN** a standby worker is connected via `/internal/tunnel` and a client posts a streaming `/v1/chat/completions` request
- **THEN** the gateway SHALL wake the standby worker over the WebSocket if cold, stream SSE token chunks back to the client with full TTFT and token telemetry, and send a `stop` frame once `idle_timeout_sec` elapses

### Requirement: Multi-Replica Concurrency Autoscaling and Ordered Provider Failover
When all active workers for a deployment have `in_flight >= max_concurrent_per_worker` and active replicas are below `max_replicas`, the gateway SHALL provision additional workers up to `max_replicas`, preferring available `"remote-node"` standby nodes first and failing over across `provider_id` and `fallback_provider_ids` in order when a provider has no capacity or errors.

#### Scenario: Scaling out to a fallback cloud provider when local standby is saturated or offline
- **WHEN** a deployment specifies `providerId` as `"remote-node"` with `fallbackProviderIds: ["local-aws-emulator"]` and `maxReplicas: 2`, and concurrent requests exceed the single standby node's capacity (or no standby node is connected)
- **THEN** the gateway SHALL automatically spawn an overflow worker on the fallback provider up to `maxReplicas` and scale it back down once idle

### Requirement: Crash-Safe Persistent Worker Lease Reconciliation
The gateway SHALL keep a lease for every cloud machine at the control plane (`POST /internal/leases`, `DELETE /internal/leases/:workerId`) from the moment the provider has returned the machine's ID until the provider has confirmed its deletion. At startup it SHALL go through the existing leases (`GET /internal/leases`): re-adopt reachable HTTP workers, wait for tunnel workers that had joined to reconnect, and delete every other machine.

#### Scenario: Reconciling persisted worker leases on gateway restart
- **WHEN** the gateway starts up and `GET /internal/leases` returns a persisted cloud worker lease whose HTTP endpoint is no longer reachable
- **THEN** the gateway SHALL invoke `ComputeProvider::terminate` for that `provider_instance_id` and delete the stale lease record once the provider has confirmed

#### Scenario: A tunnel worker returns after a gateway restart
- **WHEN** the gateway restarts while a cloud worker is connected over `/internal/tunnel`, and the worker reconnects within `WORKER_RECONNECT_TIMEOUT_SEC`
- **THEN** the gateway SHALL send it requests again without starting another machine

#### Scenario: The gateway stopped while a machine was starting
- **WHEN** the gateway starts up and finds the lease of a machine whose worker never joined
- **THEN** it SHALL delete that machine

#### Scenario: The control plane is away when the gateway starts
- **WHEN** `GET /internal/leases` fails at startup
- **THEN** the gateway SHALL ask again until it gets an answer, SHALL start no cloud machine before that, and SHALL close the connection of a cloud worker it does not know with WebSocket code `1013` (try again later)

#### Scenario: The provider of a lease cannot be resolved
- **WHEN** a lease arrives without its provider record, for example because the credentials cannot be decrypted
- **THEN** the gateway SHALL keep the lease, log an error that names the machine, and try again later

### Requirement: Explicit Provider Target Precedence and Upstream Model Rewriting
The gateway SHALL resolve an optional target provider across `/v1/chat/completions`, `/v1/messages`, and `/v1/messages/count_tokens` using precedence inline `model@provider` > `x-ngpu-provider` header > API key pinned `providerId` > default deployment, authorize against `allowedModels`, and rewrite upstream `model` payloads to the base `modelId`.

#### Scenario: Routing an inline model@provider request and rewriting the upstream model field
- **WHEN** an authorized client sends `POST /v1/chat/completions` with `"model": "qwen-coder@local-aws-emulator"`
- **THEN** the gateway SHALL resolve deployment topology for `qwen-coder` on `local-aws-emulator`, forward `"model": "qwen-coder"` to the worker engine, and record usage against base `modelId: "qwen-coder"`

#### Scenario: Routing via a provider-pinned API key and overriding with x-ngpu-provider
- **WHEN** a coding harness authenticates with an API key pinned to `mac-studio` (`allowedModels: ["qwen-coder"]`) and sends `"model": "qwen-coder"` without override, and a second request adds `x-ngpu-provider: local-aws-emulator`
- **THEN** the first request SHALL route to `mac-studio` and the second request SHALL route to `local-aws-emulator`

#### Scenario: Rejecting a provider target excluded by model@provider key scoping
- **WHEN** a client authenticates with an API key whose `allowedModels` is `["qwen-coder@mac-studio"]` and requests `"model": "qwen-coder@local-aws-emulator"`
- **THEN** the gateway SHALL return HTTP `403 Forbidden` without triggering worker provisioning

### Requirement: Provider-Isolated Worker Pools and Targeted Standby Claiming
The gateway SHALL isolate warm worker pools, pending joins, and reconciled worker leases by `(modelId, providerId)` so concurrent requests targeting different providers for the same model wake and reuse separate workers, and SHALL match `node://<nodeId>` endpoints or matching `node_id` when claiming `remote-node` standby tunnels.

#### Scenario: Concurrent harnesses targeting standby Metal and emulated EC2 for the same model
- **WHEN** one harness requests `qwen-coder@mac-studio` while `qwen-coder@local-aws-emulator` is already warm
- **THEN** the gateway SHALL NOT route the `mac-studio` request to the `local-aws-emulator` worker and SHALL instead wake and route to a separate `mac-studio` worker

#### Scenario: Claiming a specific standby Mac among multiple connected tunnel nodes
- **WHEN** two standby nodes (`mac-studio` and `mac-mini`) are connected to `/internal/tunnel` and a `remote-node` provider configured with `endpointUrl: "node://mac-studio"` is targeted
- **THEN** the gateway SHALL dispatch `spawn` exclusively to the `mac-studio` standby tunnel

### Requirement: Provider-Qualified Model Discovery on GET /v1/models
In addition to authorized base model entries, `GET /v1/models` SHALL return `<modelId>@<providerId>` entries for each configured primary and fallback provider on active deployments authorized for the caller's API key.

#### Scenario: Listing base and provider-qualified model IDs for interactive harness pickers
- **WHEN** `qwen-coder` is deployed across `mac-studio` and `local-aws-emulator` and an authorized coding harness calls `GET /v1/models`
- **THEN** the response `data` array SHALL include `qwen-coder`, `qwen-coder@mac-studio`, and `qwen-coder@local-aws-emulator`

### Requirement: Atomic Multi-Node Gang Scheduling and Transport Selection
When claiming a `remote-node` provider with a `gang://` `endpointUrl`, the gateway SHALL verify that every member standby node is connected, idle, advertises a `peerAddr`, and collectively meets `model.vramRequiredMb`, select `jaccl` when all members report `rdmaDevice` (unless `transport=ring`) or `ring` otherwise, and coordinate Rank `0..N-1` `SpawnEngine` barriers while routing `/v1/*` traffic to Rank `0`.

#### Scenario: Pooling combined VRAM across a two-node standby gang
- **WHEN** two idle standby nodes (`mac-0` and `mac-1`, each `32768` MiB VRAM with `peerAddr` set) are connected to `/internal/tunnel` and a deployment requiring `49152` MiB VRAM targets `gang://mac-0,mac-1`
- **THEN** the gateway SHALL claim both nodes atomically, send rank-indexed `SpawnEngine` payloads (`rank: 0` and `rank: 1`, `worldSize: 2`), await `EngineReady` from both ranks, and proxy `/v1/chat/completions` through `mac-0`'s tunnel

#### Scenario: Failing over to cloud when any gang member is offline
- **WHEN** a deployment targets `gang://mac-0,mac-1` with `fallbackProviderIds: ["local-aws-emulator"]` and only `mac-0` is connected
- **THEN** the gateway SHALL leave `mac-0` unclaimed (`busy: false`) and provision the worker on `local-aws-emulator`

### Requirement: Coordinated Gang Teardown and Member Disconnect Fencing
The gateway SHALL treat all ranks of an active gang as one logical worker unit: dispatching `StopEngine` to every member rank simultaneously on idle timeout or boot failure, and immediately stopping surviving sibling ranks and evicting the logical worker if any member's WebSocket tunnel disconnects.

#### Scenario: Atomic idle scale-to-zero across all gang ranks
- **WHEN** an active two-node gang worker has zero in-flight requests for longer than `idle_timeout_sec`
- **THEN** the gateway SHALL dispatch `StopEngine` to both `rank: 0` and `rank: 1` and mark both standby nodes `busy: false`

#### Scenario: Fencing surviving ranks when a follower tunnel disconnects
- **WHEN** `rank: 1` disconnects from `/internal/tunnel` while a two-node gang is warm
- **THEN** the gateway SHALL immediately send `StopEngine` to `rank: 0`, release `rank: 0`'s busy lock, and evict the gang worker from the warm routing pool

### Requirement: Authenticated Overflow Shard Streaming for Remote Local Workers
The gateway SHALL expose `GET /internal/s3-overflow/{bucket}/{shard_file}` protected by `x-cluster-token`, streaming local emulator overflow shards from `.data/s3-overflow/` and rejecting path traversal or missing cluster authentication.

#### Scenario: Secondary Mac worker streams an emulator overflow shard from the gateway
- **WHEN** an authenticated worker requests `GET /internal/s3-overflow/inference-weights/model.gguf.part.00016` with a valid `x-cluster-token`
- **THEN** the gateway SHALL stream the matching shard bytes (`200 OK`), and SHALL return `401 Unauthorized` without a valid token or `400`/`404` for invalid or missing shard names

### Requirement: Per-Peer Gang VRAM and Model Memory Propagation
When dispatching `SpawnEngine` or worker bootstrap payloads, the gateway SHALL include `vramRequiredMb` and each gang member's advertised `vramMb` so workers can validate per-rank memory capacity before launching non-sharded fallback engines.

#### Scenario: Propagating model VRAM requirement and peer VRAM capacities to gang ranks
- **WHEN** the gateway claims a two-node `gang://` for a `49152` MiB model across two `32768` MiB standby nodes
- **THEN** each rank's `SpawnEngine` bootstrap payload SHALL carry `vramRequiredMb: 49152` and `vramMb: 32768` on both `GangPeerSpec` entries

### Requirement: Per-Chunk Stream Silence Timeout and Configurable Startup Budgets
The gateway SHALL enforce a configurable response-header timeout and a per-chunk stream silence timeout (`UPSTREAM_STREAM_IDLE_TIMEOUT_SEC`, defaulting to `300` seconds of inactivity between chunks) rather than capping total wall-clock stream duration at 300 seconds, and SHALL allow configuring cold-start acquisition, standby engine spawn, and engine stop timeouts via environment variables.

#### Scenario: Long-running streaming response continues past five minutes while chunks arrive
- **WHEN** an inference stream actively emits SSE chunks for longer than the per-chunk silence threshold without stalling between chunks
- **THEN** the gateway SHALL continue streaming the complete response to the client without terminating the request at total wall-clock timeout

#### Scenario: Stalled upstream stream fails once silence exceeds idle threshold
- **WHEN** an active upstream response stream emits no bytes for longer than `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC`
- **THEN** the gateway SHALL terminate the stalled upstream stream, end the client's stream with an error event, and release the worker lease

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

### Requirement: Engine, Cached-Token, and Throughput Usage Attribution
The gateway SHALL extract `cachedTokens`, `promptTokPerSec`, `generationTokPerSec`, `engine`, `engineVersion`, and `providerId` across streamed and non-streaming `/v1/chat/completions` and `/v1/messages` responses (preferring engine-reported timings and falling back to stream prefill and generation intervals), record `ttftMs: 0` on non-streaming responses, and send those fields to `/internal/usage`.

#### Scenario: Recording engine timings, cached prompt tokens, and build fingerprint on a stream
- **WHEN** a warm `llama-server` or `splash` worker streams `/v1/chat/completions` or `/v1/messages` reporting cached input tokens, prompt/generation `tok/s` (or multi-chunk stream deltas), and a `system_fingerprint` or `Server` header
- **THEN** the gateway SHALL post non-zero `cachedTokens`, `promptTokPerSec`, and `generationTokPerSec` along with `engine`, `engineVersion`, and `providerId` to `/internal/usage`

#### Scenario: Separating non-streaming total latency from streaming TTFT
- **WHEN** a client sends a non-streaming (`stream: false`) request to `/v1/chat/completions` or `/v1/messages`
- **THEN** the gateway SHALL record the full request duration in `totalLatencyMs` and record `ttftMs: 0` in `/internal/usage`

### Requirement: Prompt and Accurate Start Failures on Standby Nodes
When a gang member fails while the gang starts, the gateway SHALL stop all members and fail the start within seconds, without waiting for the members that are still starting. The error SHALL name each member that failed with its reason, and the members that were still starting. When a start times out, on a gang or on a single standby node, the gateway SHALL send `StopEngine` to the nodes it had claimed.

#### Scenario: One member fails while another is still loading
- **WHEN** `mac-1` answers `SpawnEngine` with an `EngineError` while `mac-0` is still loading
- **THEN** the gateway SHALL send `StopEngine` to both members and fail the request with an error that gives `mac-1`'s reason and lists `mac-0` as still starting

#### Scenario: A member does not become ready in time
- **WHEN** `mac-0` reports `EngineReady` and `mac-1` reports nothing within `STANDBY_SPAWN_TIMEOUT_SEC`
- **THEN** the error SHALL name `mac-1` and not `mac-0` as the member that was not ready, and both members SHALL receive `StopEngine`

### Requirement: Recovery From an Engine That Stopped by Itself
When a standby node reports `engineExited` for the worker it is running, the gateway SHALL take that worker out of rotation, stop the engines on all of its nodes, and fail its open replies with the reported reason. It SHALL ignore reports about workers that the node no longer runs.

#### Scenario: A follower crashes while the gang writes a reply
- **WHEN** `mac-1` sends `engineExited` while a two-node gang is streaming a reply through `mac-0`
- **THEN** the client's reply SHALL end with an error that names `mac-1` and the reason, `mac-0` SHALL receive `StopEngine`, and the next request SHALL start the gang again

#### Scenario: An engine stops while its gang is still starting
- **WHEN** `mac-1` has reported `EngineReady` and then sends `engineExited` while `mac-0` is still loading
- **THEN** the start SHALL fail with `mac-1`'s reason, and no worker SHALL be added to the routing pool

#### Scenario: The engine of a single standby node crashes
- **WHEN** a standby node without a gang sends `engineExited` between two requests
- **THEN** the next request SHALL wake the node again instead of being sent to the engine that is gone

### Requirement: Broken Streams End With an Error
The gateway SHALL end a streamed reply with an error event in the format of the endpoint, and without `[DONE]`, when the event stream from the engine fails or ends before a finish reason, `[DONE]`, `message_stop` or an error event of its own has arrived. A streamed request that already has its `200 OK` SHALL get such an event too when no worker can be started for it and when the engine refuses it.

#### Scenario: The engine dies in the middle of a reply
- **WHEN** the connection to the engine closes after some chunks of a streamed `/v1/chat/completions` reply and before its last one
- **THEN** the client SHALL receive the chunks that arrived, followed by a `data:` event with an `error` object

#### Scenario: A complete reply stays as it is
- **WHEN** an upstream event stream ends after `[DONE]`, or after a chunk with a `finish_reason`
- **THEN** the gateway SHALL pass it on unchanged

#### Scenario: An engine refuses the request that woke it
- **WHEN** a streamed `/v1/messages` request wakes an engine, and the engine answers with status `400` and a JSON error
- **THEN** the client SHALL receive an `event: error` with the engine's message instead of the JSON body

### Requirement: Cloud Machines Are Deleted Until the Provider Confirms
The gateway SHALL repeat a failed deletion of a cloud machine, with pauses that grow to at most five minutes, until the provider confirms it. It SHALL keep the lease until then, and SHALL delete each machine independently of all others. An answer that the machine is not known SHALL count as confirmation only if the machine was created at least five minutes ago.

#### Scenario: The provider refuses the first attempt
- **WHEN** the deletion of an idle machine is answered with status `500`, and the next attempt succeeds
- **THEN** the lease SHALL still exist after the first attempt and SHALL be removed after the second

#### Scenario: A worker never joins and the first attempt fails
- **WHEN** a machine's worker has not joined within `WORKER_JOIN_TIMEOUT_SEC`, and the first deletion fails
- **THEN** the gateway SHALL repeat the deletion until the provider confirms it

#### Scenario: A provider does not answer
- **WHEN** the deletion of one machine gets no answer, and a second machine becomes idle
- **THEN** the second machine SHALL be deleted without waiting for the first

#### Scenario: The provider does not know a new machine yet
- **WHEN** a machine was created one minute ago, and its deletion is answered with "not found"
- **THEN** the gateway SHALL keep the lease and try again

#### Scenario: The machine has already gone
- **WHEN** a machine was created an hour ago, and its deletion is answered with "not found"
- **THEN** the gateway SHALL remove the lease

### Requirement: Reconnection Window for Cloud Workers
When the tunnel of a cloud worker breaks, the gateway SHALL keep its machine for `WORKER_RECONNECT_TIMEOUT_SEC` (default `60`) and send it no requests. The worker SHALL still count as a replica: requests that no other worker can take SHALL wait for it instead of starting another machine. If it does not return in time, the gateway SHALL delete its machine and start a new one for the waiting requests.

#### Scenario: The worker returns in time
- **WHEN** the tunnel of the only worker breaks, a request arrives, and the worker reconnects within the window
- **THEN** that worker SHALL answer the request, and no second machine SHALL have been started

#### Scenario: The worker does not return
- **WHEN** a request is waiting for a worker whose window ends without a reconnection
- **THEN** the gateway SHALL delete the worker's machine, and a new machine SHALL answer the request

#### Scenario: Another replica is connected
- **WHEN** one of two replicas loses its tunnel
- **THEN** requests SHALL go to the other replica without waiting

#### Scenario: The idle timeout ends inside the window
- **WHEN** a worker without a tunnel has had no request for longer than `idle_timeout_sec`
- **THEN** the gateway SHALL delete its machine without waiting for the window to end

#### Scenario: The window is switched off
- **WHEN** `WORKER_RECONNECT_TIMEOUT_SEC` is `0` and the tunnel of a cloud worker breaks
- **THEN** the gateway SHALL delete its machine at once

### Requirement: Identity of Returning Cloud Workers
The gateway SHALL take back a cloud worker only when it presents the `join_token` that its machine was started with. It SHALL take the worker ID, model and deployment from its own records and not from the worker's message. A used token SHALL NOT register another worker, and a lease SHALL hold the token only as a hash.

#### Scenario: A worker returns before its old connection has ended
- **WHEN** a worker presents its `join_token` on a new connection while the gateway still considers the old one open
- **THEN** the new connection SHALL replace the old one, and the end of the old one SHALL NOT take the worker out of rotation

#### Scenario: Nobody knows the worker
- **WHEN** a cloud worker presents a token that belongs to no machine, or to one that is being deleted
- **THEN** the gateway SHALL close the connection with WebSocket code `1008`, which tells the worker to end

#### Scenario: The message names another model
- **WHEN** a returning worker's message names another model than the one its machine was started for
- **THEN** the gateway SHALL go on using it only for the model in its own records

### Requirement: Silent Tunnels of Cloud Workers
The gateway SHALL treat the tunnel of a cloud worker as broken when nothing has arrived through it for 60 seconds, not even a ping or the answer to one.

#### Scenario: A machine freezes while a request waits
- **WHEN** a cloud worker stops reacting without closing its connection, and a request is waiting for its reply
- **THEN** the gateway SHALL end that request with an error within 90 seconds and SHALL send the worker no further requests unless it reconnects

### Requirement: Cloud Workers That Report Their End
When a cloud worker sends `engineExited`, the gateway SHALL fail its open replies with the reported reason and SHALL delete its machine at once, without a reconnection window.

#### Scenario: The engine of a cloud worker crashes
- **WHEN** a cloud worker reports that its engine has exited
- **THEN** the gateway SHALL delete the machine, and the next request SHALL start a new one

### Requirement: Fleet State of Cloud Machines
`GET /internal/fleet` SHALL list every cloud machine from its creation until its confirmed deletion with one of the states `starting`, `ready`, `reconnecting` and `deleting`, and SHALL include the last error of a deletion that has failed. For a machine that this run of the gateway has ordered, it SHALL include the `instanceType`. For a machine that is `starting`, it SHALL include as `startError` the worker's last report and what the provider says about the machine, if there is either.

#### Scenario: A deletion keeps failing
- **WHEN** a provider refuses to delete an idle machine
- **THEN** the fleet SHALL list the machine with its provider ID, the state `deleting` and the last error

#### Scenario: Seeing which GPU is running
- **WHEN** the provider has refused the first instance type of a deployment and started the second
- **THEN** the fleet SHALL list the machine with the second instance type

#### Scenario: A worker that is being restarted
- **WHEN** a worker has reported that its engine cannot load the model, and the provider restarts it
- **THEN** the fleet SHALL list the machine as `starting`, with that report in `startError`

### Requirement: Fallback to Other Instance Types
The gateway SHALL order the deployment's `instanceType` from a cloud provider first and, as long as the provider refuses the instance type, each entry of `fallbackInstanceTypes` in turn. It SHALL go on to the next provider when the list is used up, when the provider refuses every order, or when there is no clear answer. Every start SHALL begin at the top of the list again.

#### Scenario: The first GPU is sold out
- **WHEN** a request starts a deployment with two instance types, and the provider refuses the first one with status `400`
- **THEN** the gateway SHALL order the second one with a worker ID and a join token of its own, and that machine SHALL answer the request

#### Scenario: The credit is used up
- **WHEN** a provider refuses the first of three instance types with status `402`
- **THEN** the gateway SHALL NOT order the other two there, and SHALL go on to the next provider

#### Scenario: The provider gives no clear answer
- **WHEN** a provider does not answer the order for the first instance type
- **THEN** the gateway SHALL NOT order another type there, because there may already be a machine, and SHALL go on to the next provider

#### Scenario: Two clouds with names of their own
- **WHEN** a deployment has RunPod and EC2 as its providers and the instance types `NVIDIA RTX A5000` and `g6.xlarge`, and RunPod refuses both
- **THEN** the gateway SHALL order both types from EC2 in turn, until EC2 accepts `g6.xlarge`

#### Scenario: The machine is not needed any more
- **WHEN** a worker joins while the gateway goes through the instance types, and the deployment needs no other one
- **THEN** the gateway SHALL NOT order another type

### Requirement: Explanation of a Failed Start
When no provider has started a worker, the reply SHALL name each provider and each instance type that was tried, with the status or error code of the answer or the kind of failure, and SHALL refer the operator to `ngpu fleet`. This SHALL include a machine that was given up before its worker had joined, and say whether it has ended or the time was over. The reply SHALL NOT contain the provider's own message or the worker's report. The gateway's log SHALL contain both.

#### Scenario: Every GPU in the list is sold out
- **WHEN** a client asks without streaming, and the provider refuses both instance types of the deployment with status `400` and a message
- **THEN** the reply SHALL have status `503` and contain both types and `400 Bad Request`, but not the message
- **AND** the log SHALL contain the message for each type

#### Scenario: The worker has failed on its machine
- **WHEN** a client asks without streaming, the provider refuses the first instance type and starts the second, and that machine ends after its worker has reported an error of the storage
- **THEN** the reply SHALL have status `503`, name both types, and say that the second machine has ended, but SHALL NOT contain the report
- **AND** the log SHALL contain the report

### Requirement: Failed Attempts in the Fleet State
`GET /internal/fleet` SHALL list as `failedAttempts`, for every model, what has not worked at its last start: the provider, the instance type if one was ordered, how long ago it was, and the reason with the provider's message. For a machine, the reason SHALL contain the worker's last report, or else the address at which the gateway expected one. It SHALL list them also when a later attempt of that start has succeeded. The next start of the model SHALL replace them.

#### Scenario: A mistyped instance type
- **WHEN** the first instance type of a deployment is mistyped, and the provider starts the second one
- **THEN** the fleet SHALL list the refused first type next to the running machine

#### Scenario: The next start works at once
- **WHEN** the next start of the model gets its first instance type
- **THEN** the fleet SHALL list no failed attempt of that model

#### Scenario: A model that the engine cannot load
- **WHEN** a worker has reported that its engine cannot load the model, and its machine has ended
- **THEN** the fleet SHALL list the attempt with the provider, the instance type and that report

#### Scenario: A wrong public address
- **WHEN** a machine ends without a report, because its worker could not reach `GATEWAY_PUBLIC_CONTROL_URL`
- **THEN** the reason SHALL say that the worker has reported nothing, and SHALL contain that address

### Requirement: Names of Models and Providers Are Taken Literally
The gateway SHALL ask the control plane for exactly the model and the provider that a request names, whatever characters the names contain. When the answer is about another model or another provider, the gateway SHALL treat the requested one as unknown and SHALL start no worker for it.

#### Scenario: Other spellings of a deployed model
- **WHEN** `qwen` is deployed at a cloud provider with `maxReplicas: 1`, and a client with a key for all models asks for `qwen?1`, `qwen#1`, `x/../qwen` and `qwen` with a line break in it
- **THEN** the gateway SHALL answer each request as for an unknown model, and SHALL order no machine

#### Scenario: An invisible character after the provider's name
- **WHEN** a client with a key for `qwen` alone asks for `qwen@runpod-prod` followed by the character U+FEFF
- **THEN** the gateway SHALL answer as for an unknown provider, and SHALL order no machine

#### Scenario: A provider's name in the header that is not plain ASCII
- **WHEN** a request names the provider `büro-mac` in `x-ngpu-provider`
- **THEN** the gateway SHALL ask for that provider and SHALL NOT use the default one instead, and SHALL answer with status `400` when the header is not valid UTF-8

#### Scenario: A name that looks like a path
- **WHEN** a client asks for the model `../../api/v1/usage`
- **THEN** the gateway SHALL ask the control plane for nothing else than a deployment of that name

#### Scenario: A model with a slash in its name
- **WHEN** the model `Qwen/Qwen3-4B` is deployed, and an authorized client asks for it
- **THEN** the gateway SHALL start the deployment's worker, and that worker SHALL answer the request

### Requirement: No Memory of Unknown Names
The gateway SHALL keep nothing in its memory about a model or a provider that it could not look up, once the requests for it have been answered.

#### Scenario: Many names that do not exist
- **WHEN** a client with a key for `qwen` alone asks for `qwen` at 1,000 different providers that don't exist
- **THEN** the gateway SHALL hold no entry for any of them afterwards, and the worker of `qwen` SHALL go on answering

### Requirement: Gateway Secrets Stay With Their Server
The gateway SHALL follow a redirect only when scheme, host and port stay the same. Any other redirect SHALL fail the call without a request to the other server, and the gateway's log SHALL name that server. This SHALL hold for calls to the control plane, which carry the internal secret, and for requests that the gateway passes on to an engine.

#### Scenario: The control plane's address leads to another server
- **WHEN** the check of an API key is answered with a redirect to another server
- **THEN** the gateway SHALL send that server nothing, SHALL answer the client with status `502`, and SHALL name the server in its log

#### Scenario: An address without encryption
- **WHEN** `CONTROL_PLANE_URL` begins with `http://`, and the server there redirects every request to the same host with `https://`
- **THEN** the calls SHALL fail, and the log SHALL name the address with `https://`

### Requirement: Time Limit for Control Plane Calls
Every call of the gateway to the control plane SHALL fail when no complete answer has arrived after 30 seconds. Calls with a shorter limit SHALL keep it.

#### Scenario: The control plane accepts the connection and stays silent
- **WHEN** a client uses a key that the gateway has not checked yet, and the control plane never answers
- **THEN** the client SHALL get status `502` after 30 seconds

### Requirement: Reading the Catalog for GET /v1/models
For `GET /v1/models`, the gateway SHALL read the models and the deployments from the control plane with its internal secret. When it cannot read one of the two lists, it SHALL answer with status `502` and write the reason to its log. It SHALL NOT answer with an empty or a shorter list instead.

#### Scenario: The catalog needs a login
- **WHEN** the control plane refuses to list its models without a login, and an authorized client calls `GET /v1/models`
- **THEN** the gateway SHALL answer with the models and the provider-qualified names that the key may use

#### Scenario: The control plane refuses the gateway
- **WHEN** the control plane answers one of the two lists with status `401`
- **THEN** the client SHALL get status `502`, and the log SHALL name the list and the status

### Requirement: Default Worker Image
While `WORKER_CONTAINER_IMAGE` is unset or blank, the gateway SHALL start cloud machines with the published worker image of its own version, `ghcr.io/neargpu/worker-cuda:<version>`.

#### Scenario: A gateway without an image setting
- **WHEN** a gateway of version `0.3.0` starts a cloud machine while `WORKER_CONTAINER_IMAGE` is unset
- **THEN** it SHALL ask the provider for `ghcr.io/neargpu/worker-cuda:0.3.0`

#### Scenario: An operator's own image
- **WHEN** a gateway starts a cloud machine while `WORKER_CONTAINER_IMAGE` names an image
- **THEN** it SHALL ask the provider for exactly that image

### Requirement: Machines That End Before Their Worker Has Joined
While the worker of a rented machine has not joined, the gateway SHALL ask the provider for its state 2 seconds after the order, then every 10 seconds, and after failed calls at least once a minute. It SHALL give the machine up when two answers in a row say that it has ended or is not known. "Not known" SHALL count only if the provider has known it before, or if the order was at least five minutes ago. No other answer and no failed call SHALL end the start.

#### Scenario: A worker fails for good
- **WHEN** a request waits for a machine, and RunPod deletes the pod because its worker has failed four times
- **THEN** the gateway SHALL fail the request within 30 seconds after that, even if `WORKER_JOIN_TIMEOUT_SEC` is `900`
- **AND** the next request SHALL order a new machine

#### Scenario: A worker fails for good within seconds
- **WHEN** RunPod has deleted a pod 6 seconds after the order, because its worker has failed four times at once
- **THEN** the gateway SHALL fail the waiting request within 30 seconds after that

#### Scenario: A provider accepts an order and cannot deliver
- **WHEN** OpenStack accepts an order and then reports the server with the status `ERROR`
- **THEN** the gateway SHALL give the start up, and SHALL ask the provider to delete the machine until that is confirmed

#### Scenario: The provider does not know a new machine yet
- **WHEN** the first answers after an order are "not found", and the worker joins two minutes later
- **THEN** that worker SHALL answer the waiting request

#### Scenario: The provider cannot be asked
- **WHEN** every question about a machine fails, because the provider's API is out of order
- **THEN** the gateway SHALL wait for the worker until `WORKER_JOIN_TIMEOUT_SEC` is over

#### Scenario: A worker joins while the gateway draws its conclusion
- **WHEN** the worker joins after the second answer, but before the gateway has given the machine up
- **THEN** the machine SHALL stay, and its worker SHALL answer the waiting request

#### Scenario: A worker fails on an emulated machine
- **WHEN** the local worker of an emulated EC2 instance ends during its start, and the local reconciler terminates the instance
- **THEN** the gateway SHALL give the start up in the same way

### Requirement: Reports of Failed Starts
`POST /internal/nodes/start-failed` SHALL take a worker's reason for a failed start, if the request carries the cluster token and the join token of a machine whose worker has not joined. The gateway SHALL keep the last reason for each machine, and SHALL go on waiting, because the provider may restart the worker.

#### Scenario: The second attempt works
- **WHEN** a worker reports that its download has broken off, is restarted by the provider, and joins
- **THEN** it SHALL answer the waiting request, and the fleet SHALL no longer show the reason

#### Scenario: A report without the cluster token
- **WHEN** a report arrives with a missing or wrong `x-cluster-token`
- **THEN** the gateway SHALL answer `401` and keep nothing of it

#### Scenario: A report that is too long
- **WHEN** a request with a report has more than 16 KiB
- **THEN** the gateway SHALL answer `413` and keep nothing of it

#### Scenario: A report for a machine that nobody waits for
- **WHEN** the join token of a report belongs to no machine, to one whose worker has joined, or to one that is being deleted
- **THEN** the gateway SHALL answer `404` and keep nothing of it

### Requirement: Clean Reasons for Failed Starts
Before the gateway logs, keeps or shows what a worker reports or what a provider says about a machine, it SHALL treat the text like a provider's message about a refused order. A text with a secret of the order or a key of the provider in it SHALL be left out as a whole, with a note in its place. Any other text SHALL become one line of at most 500 characters.

#### Scenario: A report with a storage key in it
- **WHEN** a worker reports an error message that repeats the storage key of its order
- **THEN** neither the log nor the fleet SHALL contain that key, and the fleet SHALL say that a message was left out

#### Scenario: A report with many lines
- **WHEN** a worker reports 5,000 characters with line breaks and control characters
- **THEN** the fleet SHALL show one line of at most 500 characters from it, without control characters
