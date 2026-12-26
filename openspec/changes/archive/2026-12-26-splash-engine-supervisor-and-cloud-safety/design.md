# Design

## Context

See `proposal.md` for motivation and the delta specs for behavioral contracts. Three technical constraints shape the implementation:

1. **Splash (`incoai/splash` & M1/M2 port) supervision contract**:
   - `splash serve` natively exposes `/health` (`200 OK {"status":"ok"}`), `/v1/models`, `/v1/chat/completions`, `/v1/messages`, and `POST /v1/memory/release`, and loads either `.gguf` files or unpacked MLX directories (`--model <path>`).
   - First boot after an engine or macOS update compiles Metal shaders and calibrates Apple Neural Engine FFN splits (`56–145 s`, up to `360 s` for dense 30B models on M1 Max), exceeding the current hardcoded `90 s` / `120 s` / `180 s` startup ceilings.
   - Without `--persistent-cache` and a clean `SIGTERM` stop, `splash` discards prefix checkpoints on process exit; without `--decode-gap 5000` and `--strict-thinking auto`, staggered concurrent requests and reasoning tool loops regress.
2. **Streaming & cache lifecycle in `crates/gateway` and `crates/node-agent`**:
   - `reqwest::ClientBuilder::timeout(Duration::from_secs(300))` in `reqwest 0.12` caps total wall-clock time until the entire response body finishes, cutting off active streams at 5 minutes.
   - `SpawnedLocalEngine::stop` calls `tokio::process::Child::kill()` (`SIGKILL`), giving `llama-server --cache-disk` and `splash --persistent-cache` zero time to flush caches.
   - Dropping a client HTTP connection drops Axum's response stream on the Gateway, but `TunnelRegistry::proxy_http` sends no cancellation frame to the worker, leaving the worker's `reqwest` stream reading from `127.0.0.1` until generation finishes.
   - `serde_json` without `preserve_order` uses `BTreeMap`, alphabetizing keys inside `tools` and `messages` whenever `prepare_upstream_body` injects `stream_options.include_usage` or rewrites `model@provider`. Meanwhile, `compute_prefix_hash` hashes `messages.iter().take(2)`, which changes between Turn 1 (`[user]`) and Turn 2 (`[user, assistant, user]`) whenever `system` is passed at the top level (Anthropic `/v1/messages`) or omitted.
3. **Cloud worker registration & RunPod v2**:
   - `ScaleToZeroCoordinator::register_node` currently stores `req.provider_instance_id` verbatim, which defaults to `local-<uuid>` inside cloud containers where `PROVIDER_INSTANCE_ID` is unset—breaking `ComputeProvider::terminate` and `worker_leases` reconciliation while keeping `neargpu-local-reconciler` green only because the local reconciler injects `PROVIDER_INSTANCE_ID` on localhost.
   - `RunPodProvider` defaults to retired `https://rest.runpod.io/v1` with the v1 flat `gpuTypeIds`/`imageName`/`containerDiskInGb` body instead of `https://api.runpod.io/v2` (`image`, `gpu: { id, count }`, `disk`, `env`).

## Goals / Non-Goals

**Goals:**
- Provide an opt-in `EngineKind::Splash` (`"splash"`) backend across DB, Control Plane, Protocol, Worker, and CLI while keeping `"llama-server"` as the default cross-platform engine.
- Replace fixed 300-second total-stream cutoffs with per-chunk silence timeouts, add configurable cold-start/spawn/stop budgets, drain engines with `SIGTERM` before `SIGKILL`, propagate tunnel request cancellation on client disconnect, preserve JSON key ordering (`serde_json/preserve_order`), and keep `compute_prefix_hash` invariant across Turn 1..N for both OpenAI and Anthropic formats.
- Guarantee cloud GPU termination safety by recording the authoritative `InstanceHandle.instance_id` returned by `ComputeProvider::spawn`, enabling `WORKER_USE_TUNNEL=1` and pinned `llama.cpp` build tags on cloud containers, and migrating `RunPodProvider` to RunPod REST v2.
- Keep every runtime feature 100% testable offline (`bun run check` and `bun run e2e:offline`) without adding new external crate downloads (`indexmap` is already locked in `Cargo.lock`).

**Non-Goals:**
- Making `splash` the default engine before upstream `incoai/splash#1441` ships in a tagged release.
- Translating between OpenAI and Anthropic wire formats inside the Gateway (both `llama-server` and `splash` serve both endpoints natively).

## Decisions

### 1. `SplashBackend` Supervision & `0700` Persistent Cache Directory

- **Decision**:
  - Add `Splash` (`"splash"`) to `ModelEngine` (`packages/db/src/schema.ts`, `apps/control-plane/src/app.ts`, `packages/cli/src/cli.ts`) and `EngineKind` (`crates/protocol/src/lib.rs`, `crates/node-agent/src/engine.rs`).
  - Implement `SplashBackend` in `crates/node-agent/src/engine.rs` resolving `SPLASH_BIN` (default `"splash"`):
    - Create `<cache_dir>/splash-cache` and enforce `0o700` directory permissions on Unix (`Permissions::from_mode(0o700)`) so SSD-cached prompt states are restricted to the worker user, setting `XDG_CACHE_HOME` / `SPLASH_CACHE_DIR` on the child process.
    - Build `build_splash_serve_args(model_id, weights_path, port, cfg, draft_weights_path)`:
      `serve --model <weights_path> --served-model-name <model_id> --host 127.0.0.1 --port <port> --max-context <cfg.context_length> --persistent-cache --decode-gap 5000 --strict-thinking auto` (skipping `--decode-gap` or `--strict-thinking` if the operator explicitly overrides that flag in `cfg.extra_args`, then appending `cfg.extra_args`, and passing `--draft-model <draft_path>` when `draft_weights_path` is present).
    - Poll `GET http://127.0.0.1:{port}/health` up to `ENGINE_READY_TIMEOUT_SEC` (defaulting to `300s` for `SplashBackend`, `180s` for `LlamaServerBackend`/`MistralRsBackend`).
    - When `SPLASH_SOFT_RELEASE=1` is set on the worker, `SpawnedLocalEngine::stop` issues a best-effort `POST {base_url}/v1/memory/release` (3s timeout) so prefix state flushes cleanly before `SIGTERM`.
- **Alternatives Considered**: Running Splash permanently via an `MLX_DISTRIBUTED_BIN` shell wrapper. Rejected for steady-state use because `MLX_DISTRIBUTED_BIN` does not forward `context_length` or synced `draft_weights_path` automatically and conflates single-Mac Splash launches with distributed MLX gang settings.

### 2. Per-Chunk Stream Silence Timeout, Graceful `SIGTERM` Drain, Tunnel Cancellation & Deterministic JSON/Hashing

- **Decision**:
  - **Per-Chunk Silence Timeout**:
    - Configure inference `reqwest::Client` instances (`crates/gateway/src/main.rs`, `crates/node-agent/src/tunnel.rs`) with `.connect_timeout(Duration::from_secs(15))` and **no** global total-body `.timeout(...)`.
    - Bound initial response headers by `UPSTREAM_HEADER_TIMEOUT_SEC` (default `600s` in Gateway `dispatch_upstream_request`, `tunnel::proxy_http`, and `node-agent` `forward_http_request_to_local_engine`) and wrap every `byte_stream.next().await` / tunnel `body_rx` poll in `tokio::time::timeout(Duration::from_secs(idle_sec), ...)` (`UPSTREAM_STREAM_IDLE_TIMEOUT_SEC`, default `300s`).
  - **Configurable Cold-Start & Spawn Budgets**:
    - Read `COLD_START_TIMEOUT_SEC` (default `300`, replacing `180` in `coordinator.rs`), `STANDBY_SPAWN_TIMEOUT_SEC` (default `300`, replacing `120` in `gateway/src/tunnel.rs`), `ENGINE_STOP_GRACE_SEC` (default `12` in `node-agent`), and `ENGINE_STOP_TIMEOUT_SEC` (default `20` in `gateway/src/tunnel.rs`).
  - **Graceful `SIGTERM` -> `SIGKILL` Shutdown**:
    - Add a helper `terminate_child_gracefully(child: &mut Child, grace: Duration)` in `crates/node-agent`: on Unix, if `let Some(pid) = child.id()`, invoke `/bin/kill -s TERM <pid>` and `tokio::time::timeout(grace, child.wait()).await`; if the child does not exit within `grace` (or on non-Unix), fall back to `child.kill().await` and `child.wait().await`. Zero new Cargo crates are required.
  - **Tunnel Stream Cancellation (`CancelHttpRequest`)**:
    - Add `CancelHttpRequest { stream_id: String }` to `GatewayToNodeFrame` (`crates/protocol/src/lib.rs`).
    - In `crates/gateway/src/tunnel.rs`, wrap `ReceiverStream::new(body_rx)` in a `CancellableTunnelBodyStream` whose `Drop` implementation checks whether `session.pending_streams.remove(&stream_id)` was still active (meaning `HttpResponseEnd` had not yet arrived); if still active, it sends `GatewayToNodeFrame::CancelHttpRequest { stream_id }`.
    - In `crates/node-agent/src/tunnel.rs`, store each spawned request task's `tokio::task::AbortHandle` in `active_streams: Arc<DashMap<String, AbortHandle>>` (removing on normal completion); when `CancelHttpRequest { stream_id }` arrives, remove and call `abort_handle.abort()`, immediately closing the loopback TCP connection to the local engine.
  - **Preserving JSON Key Order & Turn-Invariant Prefix Hashing**:
    - Enable `features = ["preserve_order"]` on `serde_json` in workspace `Cargo.toml` (uses `indexmap`, already present in `Cargo.lock`).
    - Update `compute_prefix_hash(payload)` in `crates/gateway/src/coordinator.rs` to hash `tools`, top-level `system` (if present), any leading `messages` entries whose `role` is `"system"` or `"developer"`, and the **first non-system (`user`) message** only—never hashing `messages[1]` when `messages[1]` is the assistant's Turn-1 reply.

### 3. Authoritative Cloud `provider_instance_id`, `WORKER_USE_TUNNEL=1`, Pinned CUDA Tags & RunPod v2

- **Decision**:
  - **Authoritative `provider_instance_id`**:
    - Add `spawned_instance_id: Arc<std::sync::Mutex<Option<String>>>` and `registered_worker_id: Arc<std::sync::Mutex<Option<String>>>` on `PendingJoin` (or protect `WarmWorker::provider_instance_id` via `std::sync::RwLock<String>`).
    - When `ComputeProvider::spawn` returns `Ok(handle)`, store `handle.instance_id` in `spawned_instance_id`; if `register_node` runs afterwards (both HTTP `/internal/nodes/register` and tunnel `EphemeralHello`), `register_node` uses `spawned_instance_id` whenever present (or when `req.provider_instance_id` starts with `"local-"`), and if `register_node` raced ahead before `spawn` returned, the post-spawn hook updates the registered `WarmWorker`'s `provider_instance_id` and re-persists `POST /internal/leases` immediately.
  - **Cloud Container `WORKER_USE_TUNNEL=1` & Pinned CUDA Dockerfile**:
    - Update `infra/containers/worker-cuda.Dockerfile` to declare `ARG LLAMA_CPP_TAG=b13597`, pull `ghcr.io/ggml-org/llama.cpp:full-cuda-${LLAMA_CPP_TAG}` and `ghcr.io/ggml-org/llama.cpp:server-cuda-${LLAMA_CPP_TAG}`, and set `ENV WORKER_USE_TUNNEL=1`.
    - Inject `WORKER_USE_TUNNEL=1` into the container environments rendered by `RunPodProvider`, `AkashProvider`, `PrimeIntellectProvider`, and the `docker run` fallback in `AwsEc2Provider::render_cloud_init_script` (leaving bare-host `neargpu-local-reconciler` execution in direct HTTP mode so both direct HTTP lease reconciliation and WebSocket tunnel execution stay covered by offline tests).
  - **RunPod REST v2 (`https://api.runpod.io/v2`)**:
    - Change `ProviderKind::Runpod` default base URL in `crates/provisioner/src/lib.rs` to `"https://api.runpod.io/v2"`.
    - Update `RunPodProvider::spawn` in `crates/provisioner/src/runpod.rs` to send RunPod v2's `POST {base_url}/pods` schema:
      `{ "name", "image": req.container_image, "gpu": { "id": req.instance_type, "count": 1 }, "disk": disk_gb, "env": { "WORKER_BOOTSTRAP_JSON": bootstrap_str, "WORKER_USE_TUNNEL": "1" } }`.

## Risks / Trade-offs

- **[Risk] Runaway child engine ignores `SIGTERM` during `StopEngine`** → **Mitigation**: Bound `SIGTERM` wait strictly to `ENGINE_STOP_GRACE_SEC` (default `12s`, well inside the Gateway's `ENGINE_STOP_TIMEOUT_SEC` default `20s`), escalating automatically to `SIGKILL` (`child.kill()`) so GPU memory is always reclaimed.
- **[Risk] `preserve_order` changing `Cargo.lock` dependency graph** → **Mitigation**: Verified `indexmap` is already present in `Cargo.lock` (line 1432); verify with `bun run check` (`cargo clippy`, `cargo test`, `cargo deny check`).
- **[Risk] Splash upstream re-prefill issue (`incoai/splash#1345`) on Qwen4 follow-ups** → **Mitigation**: Keep `llama-server` as the default engine across all commands and document `splash` as an opt-in Apple Silicon engine with recommended flags and version pinning.
