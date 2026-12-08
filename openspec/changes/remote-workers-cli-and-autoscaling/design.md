# Design

## Context

See `proposal.md` for motivation. Currently:
- `crates/node-agent/src/engine.rs` binds `llama-server` to `127.0.0.1` and registers `http://127.0.0.1:<port>` with the Gateway, preventing a worker on a separate Mac or NAT-isolated cloud pod from serving traffic without inbound port exposure.
- `crates/gateway/src/coordinator.rs` tracks a single `waking: Option<Arc<Notify>>` per model in memory without `1 -> maxReplicas` scale-out, fallback provider chains, or persisted cloud instance leases.
- Inspection of `Cargo.lock` confirms `axum` (`ws` feature), `tokio-tungstenite = "0.29.0"`, `tokio-rustls = "0.26.6"`, `rustls = "0.23.46"`, `rustls-pki-types = "1.16.0"`, and `webpki-roots = "1.0.12"` are already locked locally, allowing full `ws://` and `wss://` client/server WebSocket implementation with `cargo test --workspace --offline` and zero new crate downloads.

## Goals / Non-Goals

**Goals:**
- Multiplex control (`spawn`, `stop`) and `/v1/*` HTTP/SSE data streams over a single outbound `ws://` / `wss://` WebSocket per worker with `20s` `Ping`/`Pong` keepalives.
- Support local-first multi-Mac standby pooling (`ProviderKind::RemoteNode`) that seamlessly bursts or fails over to cloud GPU providers (`fallbackProviderIds`) up to `maxReplicas`.
- Persist active worker leases in PostgreSQL so Gateway restarts never leak billed cloud GPUs.
- Deliver a zero-dependency Bun operator CLI (`packages/cli`, `ngpu`) and a ready-to-deploy Cloudflare Containers Durable-Object Gateway wrapper (`infra/cloudflare-gateway/`).

**Non-Goals:**
- Replacing direct HTTP proxying when workers reside on the same VPC/host (both `http://...` and `tunnel://<worker_id>` coexist transparently).
- Cross-node distributed tensor parallelism across multiple Macs for a single request.

## Decisions

### 1. Multiplexed Reverse WebSocket Protocol (`/internal/tunnel`)

- **Choice**:
  - Mount `GET /internal/tunnel` on both public and internal Gateway routers, verifying `x-cluster-token` before upgrading via `axum::extract::ws::WebSocketUpgrade`.
  - Define typed JSON frames in `crates/protocol`:
    - `NodeToGatewayFrame`: `StandbyHello { node_id, hostname, vram_mb }`, `EphemeralHello { registration: NodeRegistrationRequest }`, `EngineReady { request_id, worker_id, model_id }`, `EngineError { request_id, message }`, `EngineStopped { request_id, worker_id }`, `HttpResponseHead { stream_id, status, content_type }`, `HttpResponseChunk { stream_id, chunk_b64 }`, `HttpResponseEnd { stream_id, error }`.
    - `GatewayToNodeFrame`: `SpawnEngine { request_id, bootstrap: WorkerBootstrapPayload }`, `StopEngine { request_id, worker_id }`, `HttpRequest { stream_id, path, headers, body_b64 }`.
  - Send WebSocket `Ping` frames every `20s` so idle standby connections survive home NAT tables and Cloudflare's ~100s Proxy Read Timeout (`HTTP 524`).
  - In `crates/node-agent`, implement `neargpu-node-agent standby` (and `WORKER_USE_TUNNEL=1` for ephemeral cloud pods) using `tokio-tungstenite` over `TcpStream` (`ws://`) or `tokio_rustls::TlsConnector` trusting `webpki-roots` + optional custom CA (`wss://`), with exponential reconnect backoff (`1s..15s`) in standby mode.
  - In `crates/gateway/src/proxy.rs`, abstract upstream dispatch behind an `send_upstream(...)` helper supporting both `reqwest` (`http://` / `https://`) and `TunnelHandle` (`tunnel://<worker_id>`), feeding the exact same `SseUsageObserver` and token-accounting pipeline.
- **Alternatives considered**:
  - *Requiring Tailscale/VPN + open worker ports*: Rejected — fails on zero-inbound-port Akash/RunPod containers and requires host firewall configuration on secondary Macs.
  - *gRPC / HTTP2 reverse streams (`tonic`)*: Rejected — `tonic`/`prost` are not in `Cargo.lock` (breaking offline builds) and Cloudflare Tunnel / Workers handle standard WebSockets natively.

### 2. Local-First Failover & `1 -> maxReplicas` Concurrency Autoscaling

- **Choice**:
  - Add `fallback_provider_ids: jsonb` (`string[]`, default `[]`) and `max_concurrent_per_worker: integer` (default `4`) to `deployments` (via idempotent `ALTER TABLE ... ADD COLUMN IF NOT EXISTS` in `packages/db/src/migrate.ts`), and return resolved `fallbackProviders: ProviderRecord[]` from `GET /internal/deployments/:modelId`.
  - In `ScaleToZeroCoordinator::acquire_worker`:
    1. Inspect warm workers for `model_id`. If at least one warm worker has `in_flight < max_concurrent_per_worker`, route stickily by `prefix_hash` among unsaturated warm workers.
    2. If zero workers exist, OR all warm workers have `in_flight >= max_concurrent_per_worker` and `warm_count + provisioning_count < max_replicas`, spawn a new replica (`provisioning_count += 1`). While `warm_count > 0` and a scale-out replica is booting, or when `warm_count >= max_replicas`, route incoming requests to the least-loaded warm worker (or wait on `Notify` when `warm_count == 0`).
    3. When provisioning a replica, iterate `[primary_provider, ...fallback_providers]`:
       - `ProviderKind::RemoteNode`: select an idle connected standby node with `vram_mb >= model.vram_required_mb`, send `SpawnEngine`, and await `EngineReady` (returning the standby node to idle via `StopEngine` on `idle_timeout_sec` instead of disconnecting its tunnel).
       - Cloud `ComputeProvider`: call `provider.spawn(...)`; on spawn error or readiness timeout, log warning and immediately try the next provider in the chain.
- **Alternatives considered**:
  - *Queueing forever on 1 replica until timeout*: Rejected — prevents parallel `SWE-bench` runs and multi-user sessions from utilizing `maxReplicas`.

### 3. PostgreSQL `worker_leases` Persistence & Startup Reconciliation

- **Choice**:
  - Create `worker_leases` table (`worker_id`, `deployment_id`, `model_id`, `provider_id`, `provider_instance_id`, `inference_base_url`, `idle_timeout_sec`, `created_at`, `updated_at`) and `x-internal-secret` routes `GET /internal/leases`, `POST /internal/leases`, `DELETE /internal/leases/:workerId`.
  - Persist a lease whenever a cloud worker registers (`POST /internal/leases`) and delete it when the idle reaper terminates it (`DELETE /internal/leases/:workerId`).
  - On Gateway boot, spawn `reconcile_persisted_leases()`: re-adopt any direct HTTP worker whose `/health` returns `200 OK`, and invoke `ComputeProvider::terminate` + `DELETE /internal/leases/:workerId` for unreachable or orphaned cloud provider instances.

### 4. `@neargpu/cli` (`ngpu`) & Cloudflare Durable-Object Gateway Wrapper

- **Choice**:
  - Build `packages/cli` (`bun run ngpu`) with pure Bun APIs (`node:util` `parseArgs`, `fetch`, `node:fs/promises`), storing config at `NGPU_CONFIG_PATH` (default `~/.config/neargpu/config.json`, `chmod 0o600`). Support `login` (`--email`/`--password` or `--device` polling Better Auth's `/api/auth/device/code` & `/api/auth/device/token`), `providers list|add`, `models list|push`, `deployments list|create`, `keys list|create|revoke`, `node join`, `fleet`, and `usage`.
  - Add `infra/cloudflare-gateway/` (`wrangler.jsonc` + `src/index.ts`) declaring a Cloudflare Container backed by `../containers/gateway.Dockerfile` with `scheduling_policy: "durable_object"`, forwarding all requests and `Upgrade: websocket` connections to `idFromName("primary-gateway")`.

## Risks / Trade-offs

- **[Risk] Base64 framing overhead on WebSocket chunks** → **Mitigation**: LLM SSE token deltas and JSON payloads are small text frames (tens of bytes to a few KB), where base64 overhead over localhost/WAN is negligible (`< 0.1 ms`), while keeping `crates/protocol` 100% serde-JSON debuggable and compatible across text WebSocket proxies.
- **[Risk] Standby Mac disconnects abruptly (lid closed / sleep) mid-request** → **Mitigation**: WebSocket read loop EOF immediately evicts that `tunnel://<worker_id>` worker from the Gateway routing pool, fails or retries pending stream setup cleanly, and triggers immediate fallback provisioning on `fallbackProviderIds` for subsequent requests.
- **[Risk] Pre-existing local PGlite or Neon DBs lack new deployment columns or `worker_leases`** → **Mitigation**: `packages/db/src/migrate.ts` uses `CREATE TABLE IF NOT EXISTS "worker_leases"` and `ALTER TABLE "deployments" ADD COLUMN IF NOT EXISTS` statements.

## Migration Plan

1. Deploy Control Plane (`packages/db` + `apps/control-plane`): idempotent DDL adds `worker_leases` and `deployments.fallback_provider_ids` / `max_concurrent_per_worker`; defaults keep existing deployments 100% backwards-compatible.
2. Deploy Rust Gateway & `neargpu-node-agent`: `/internal/tunnel` becomes available alongside existing `/internal/nodes/register`.
3. Join secondary Macs with `bun run ngpu node join --gateway-url ... --cluster-token ...` and optionally configure `fallbackProviderIds` for automatic cloud spillover.
