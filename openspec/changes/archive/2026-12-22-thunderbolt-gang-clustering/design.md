# Design

## Context

See `proposal.md` for motivation and the delta specs for behavioral requirements. Today `nearGPU` connects standby Apple Silicon Macs outbound via `GET /internal/tunnel` (`crates/gateway/src/tunnel.rs` and `crates/node-agent/src/tunnel.rs`), but three constraints prevent pooling multiple Thunderbolt-cabled Macs into one logical scale-to-zero worker:

1. `StandbyHello` only reports `{ node_id, hostname, vram_mb }` without local Thunderbolt Bridge IP (`peerAddr`) or macOS 26.2+ Thunderbolt 5 RDMA interface (`rdmaDevice`) metadata, and `TunnelRegistry::claim_and_spawn_standby` claims a single node where `node.vram_mb >= vram_required_mb`.
2. `TunnelRegistry` binds `worker_sessions` (`worker_id -> TunnelSession`) and `standby_by_worker` (`worker_id -> String`) 1-to-1 to a single node, so idle reaping (`stop_standby_worker`) and WebSocket disconnect cleanup cannot fence a multi-node gang atomically.
3. `EngineBackend` (`crates/node-agent/src/engine.rs`) assumes every spawned worker exposes a localhost HTTP server (`/health` or `/v1/models`) and currently lacks an `"mlx"` distributed backend (`jaccl` RDMA / TCP `ring` hostfiles) or `RING_CONFIG` generation on `MistralRsBackend`.

## Goals / Non-Goals

**Goals:**
- Pool 2+ Thunderbolt-cabled Macs into a single scale-to-zero logical GPU worker whose combined unified memory satisfies `model.vram_required_mb`, while keeping `/v1/*` HTTP/SSE ingress multiplexed over Rank `0`'s existing `/internal/tunnel` WebSocket.
- Support both macOS 26.2+ Thunderbolt 5 zero-copy RDMA (`jaccl`) and Thunderbolt 3/4 / 10GbE / loopback TCP collectives (`ring`) across `MlxBackend` (`engine: "mlx"`) and `MistralRsBackend` (`engine: "mistral-rs"`).
- Guarantee all-or-nothing gang claiming, startup barrier synchronization, idle scale-to-zero teardown, and disconnect fencing so orphaned RDMA queue pairs or half-loaded VRAM never leak on surviving Macs.

**Non-Goals:**
- Routing collective tensor/pipeline traffic through the Gateway's WebSocket tunnel or across WAN links.
- Mid-generation elastic rank resizing without restarting the gang.

## Decisions

### 1. `gang://` Provider Endpoint Grammar and Transport Negotiation

- **Decision**: Represent a multi-Mac Thunderbolt gang on a `"remote-node"` provider via `endpointUrl`:
  - Grammar: `gang://<node0>,<node1>[,<nodeK>...][?transport=auto|jaccl|ring]` (requiring `>= 2` distinct, ordered node IDs where `<node0>` is Rank `0` and `<node1>..<nodeK>` are Ranks `1..N-1`).
  - Validate `gang://` syntax on `POST /api/v1/providers` (`apps/control-plane/src/app.ts`) so invalid member lists (`< 2` nodes, empty IDs, duplicate node IDs, or unknown `transport` query values) fail immediately with HTTP `400 Bad Request`.
  - Transport selection during gang claim:
    - `transport=jaccl`: requires every member node to advertise a non-empty `rdma_device` and `peer_addr`; otherwise gang claim returns `None` (allowing fallback to `fallbackProviders`).
    - `transport=ring`: requires every member node to advertise a non-empty `peer_addr` and uses TCP `ring`.
    - `transport=auto` (default): selects `jaccl` when all member nodes advertise both `rdma_device` and `peer_addr`, and selects `ring` when all member nodes advertise `peer_addr`.
- **Alternatives Considered**: Introducing separate `compute_gangs` database tables. Rejected because encoding `gang://` on `compute_providers.endpoint_url` composes directly with `explicit-provider-targeting` (`model@tb-gang`, `ngpu keys create --provider tb-gang`, and `fallbackProviderIds`) with zero PostgreSQL DDL migrations.

### 2. Deadlock-Free Atomic Gang Claiming, Rank Barrier, and Disconnect Fencing

- **Decision**:
  - Guard standby node reservation in `TunnelRegistry` with an asynchronous `claim_lock: Mutex<()>` held only during the in-memory check-and-reserve pass (never across network I/O), preventing lock-order deadlocks when concurrent deployments inspect overlapping node sets.
  - Under `claim_lock`, verify all `N` member nodes exist in `standby_nodes`, are idle (`active_worker_id.is_none()`), satisfy transport connectivity requirements, and satisfy `members.iter().map(|n| u64::from(n.vram_mb)).sum::<u64>() >= u64::from(vram_required_mb)`. Reserve all `N` nodes with shared `worker_id = format!("wrk-gang-{}", Uuid::new_v4())`.
  - Assign deterministic per-rank collective ports `base_port + (rank as u16)` (derived from a stable hash of `worker_id` in `32000..52000`, unless a node's `peer_addr` explicitly includes `:port`) so multi-rank gangs work both across separate Thunderbolt IPs (`169.254.10.1`, `169.254.10.2`) and across two local standby processes sharing `127.0.0.1` in offline tests without `EADDRINUSE` collisions.
  - Dispatch `SpawnEngine` concurrently to Ranks `1..N-1` and Rank `0` carrying `GangBootstrapConfig` on `WorkerBootstrapPayload` (`gang_id`, `world_size`, `rank`, `transport`, `coordinator_addr`, `peers: Vec<GangPeerSpec>`).
  - Wait for `EngineReady` across all `N` ranks (`tokio::try_join_all` with startup timeout). On success, register **Rank `0`'s** `TunnelSession` in `worker_sessions` for `/v1/*` HTTP/SSE proxying and record all `N` node IDs in `gang_members_by_worker: DashMap<String, Vec<String>>`.
  - **Failure & Disconnect Fencing**:
    - If any rank fails or times out during `SpawnEngine`, immediately dispatch `StopEngine` to all members, clear `active_worker_id` on all `N` nodes, and return an error so `ScaleToZeroCoordinator` can fail over to `fallbackProviders`.
    - In `stop_standby_worker(worker_id)`, look up all `N` member node IDs in `gang_members_by_worker` and send `StopEngine` concurrently to every rank before clearing `active_worker_id`.
    - When **any** standby WebSocket disconnects (`run_gateway_ws_session` exit) while holding `active_worker_id = Some(wrk_id)`, invoke `fence_disconnected_worker(&coord, &wrk_id, &disconnected_node_id)`: evict `wrk_id` from `ScaleToZeroCoordinator`, abort pending HTTP streams on Rank `0`, and dispatch `StopEngine` to all surviving sibling ranks so no orphaned RDMA queue pairs or follower shard processes remain loaded.

### 3. Worker Runtime: `MlxBackend` (`jaccl` / `ring`), `MistralRsBackend` (`RING_CONFIG`), and Headless Follower Ranks

- **Decision**:
  - Allow `SpawnedLocalEngine` in `crates/node-agent/src/tunnel.rs` to represent either a **Head Rank (`rank == 0` or standalone)** with a local `http://127.0.0.1:<port>` inference endpoint, or a **Follower Rank (`rank >= 1`)** with `base_url: "gang-follower://rank-<k>"` and a managed collective child process / task.
  - **`MlxBackend` (`engine: "mlx"`)**:
    - Materialize an MLX distributed hostfile JSON inside `<cache_dir>/gang/<gang_id>-rank-<rank>.json`:
      - For `transport == Ring`: array of `"ip:port"` ring endpoints ordered by rank (`["169.254.10.1:34100", "169.254.10.2:34101"]`).
      - For `transport == Jaccl`: structured MLX JACCL config (`coordinator`, `devices` RDMA matrix derived from each peer's `rdma_device`, and `ips`) compatible with `mlx.distributed` (`backend="jaccl"`).
    - When `MLX_DISTRIBUTED_BIN` is configured (or `neargpu-mlx-runner` is present on `PATH`), spawn it with `MLX_HOSTFILE`, `MLX_RANK`, `MLX_WORLD_SIZE`, `MLX_DISTRIBUTED_BACKEND=jaccl|ring`, and `JACCL_COORDINATOR` (passing `--port <http_port>` on Rank `0` and `--headless-worker` on Ranks `1..N-1`).
    - Provide a built-in native Rust distributed ring collective executor (`neargpu-node-agent gang-ring-worker`, used automatically when `MLX_DISTRIBUTED_BIN` is unset) that binds each rank's assigned TCP `ring` listener, completes a verified all-ranks ring handshake (`gang_id`, `rank`, `world_size`) across all peers before reporting `EngineReady`, monitors continuous TCP ring liveness across ranks, and delegates Rank `0`'s `/v1/*` generation to local Metal `llama-server`—enabling 100% offline, deterministic multi-rank gang verification on a single Mac in `bun run e2e:offline` without external downloads.
  - **`MistralRsBackend` (`engine: "mistral-rs"`)**:
    - When `bootstrap.gang` is `Some(gang)`, write a `mistral.rs`-compatible `RING_CONFIG` JSON file mapping this rank's listen address, next-peer ring address, `rank`, and `world_size`, and inject `RING_CONFIG=<path>` and `MISTRALRS_NO_NCCL=1` into the `mistralrs` subprocess environment (waiting for `/v1/models` on Rank `0` and process stability on follower ranks).

## Risks / Trade-offs

- **[Risk] Thunderbolt 5 RDMA (`jaccl`) requires macOS 26.2+ and TB5 hardware with RDMA enabled** → **Mitigation**: `transport=auto` checks explicit `--rdma-device` advertisement from every gang member and falls back transparently to TCP `ring` over Thunderbolt IP Bridge (`169.254.x.x`) on Thunderbolt 3/4 Macs (such as M1–M3 Max).
- **[Risk] Single member sleep/unplug stalls the entire gang** → **Mitigation**: Disconnect fencing immediately stops surviving sibling ranks, frees unified memory across all Macs, evicts the gang worker, and lets `ScaleToZeroCoordinator` fail over subsequent requests to configured `fallbackProviders`.

## Migration Plan

1. Backward-compatible protocol extension: `peer_addr`, `rdma_device`, and `bootstrap.gang` use `#[serde(default, skip_serializing_if = "Option::is_none")]`, so existing single-node standby daemons and deployments continue operating unchanged.
2. No destructive database migration is required (`engine` is a `text` column in PostgreSQL/PGlite validated at the application schema layer).
