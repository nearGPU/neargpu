# worker-runtime Specification

## Purpose
Executes inside ephemeral or local GPU worker environments as a static Rust sidecar that streams sharded model weights from S3-compatible storage, manages native inference engines (`llama-server` and `mistral.rs`), registers outbound with the gateway, and reconciles emulated EC2 state locally.

## Requirements

### Requirement: Concurrent Sharded S3 Weight Synchronization
The worker node agent SHALL support seeding and pulling multi-gigabyte `.gguf` and `.safetensors` artifacts across S3-compatible stores using concurrent 16 MiB shards and a JSON manifest, caching verified weights locally, and spilling overflow shards cleanly when targeting `aws/aws-emulator`'s 1 GiB in-memory S3 cap.

#### Scenario: Cold worker pulls sharded weights and warm worker hits cache
- **WHEN** `ensure_weights_from_s3` runs against an S3 manifest URI for the first time and then runs a second time for the same URI
- **THEN** the first run SHALL reassemble all shards concurrently into the local worker cache matching `total_bytes`, and the second run SHALL verify the cached file length against the S3 manifest without re-downloading shards

### Requirement: Native Inference Engine Lifecycle
The worker node agent SHALL launch and health-check native compiled inference servers (`llama-server` with `--jinja` and `--cache-reuse`, or `mistralrs`) on an ephemeral localhost port, register outbound with the gateway using its one-time `join_token`, and terminate the child engine process cleanly on shutdown.

#### Scenario: Worker boots llama-server and registers ready
- **WHEN** `node-agent` starts with a valid `WORKER_BOOTSTRAP_JSON` specifying `engine: "llama-server"`
- **THEN** it SHALL wait for `GET /health` to return HTTP 200 before posting `NodeRegistrationRequest` to `/internal/nodes/register`

### Requirement: Local Emulated EC2 Reconciler and Orphan Garbage Collection
In local offline mode, `neargpu-local-reconciler` SHALL poll `ec2:DescribeInstances` on `aws/aws-emulator`, spawn a local `node-agent` subprocess for each active managed instance, stop the subprocess when the instance terminates, and terminate orphaned emulated EC2 instances whose `join_token` is expired or rejected.

#### Scenario: Reconciler cleans up terminated or stale emulated instances
- **WHEN** an emulated EC2 instance transitions to `terminated` or its spawned `node-agent` exits due to an expired `join_token`
- **THEN** the reconciler SHALL terminate the local process (or call `ec2:TerminateInstances` for stale orphans) so GPU memory is reclaimed immediately

### Requirement: Standby Remote Node Mode and Outbound Reverse WebSocket Tunnel
`neargpu-node-agent` SHALL support a `standby` mode (and tunnel transport for NAT workers) that dials `ws://` or `wss://` `/internal/tunnel` with `x-cluster-token` and periodic `Ping`/`Pong` keepalives, wakes `llama-server` or `mistralrs` on `127.0.0.1` on Gateway `spawn` frames, multiplexes `/v1/*` HTTP/SSE responses over the socket, and stops the engine on `stop` frames.

#### Scenario: Remote Mac standby agent wakes local engine and streams over reverse tunnel
- **WHEN** `neargpu-node-agent standby` is connected to `/internal/tunnel` at `0 MB` GPU usage and receives a `spawn` control frame followed by a proxied `/v1/chat/completions` stream request
- **THEN** the agent SHALL verify/pull sharded weights, boot `llama-server` on `127.0.0.1`, stream SSE response chunks over the outbound WebSocket, and kill `llama-server` when a `stop` control frame arrives
