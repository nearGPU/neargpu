# Proposal

## Why

Engine research and code review surfaced three high-impact gaps across Apple Silicon performance, long-context supervisor reliability, and cloud GPU lifecycle safety:
1. **Opt-in Splash Engine Support**: Splash (`incoai/splash` Apache-2.0 and its M1/M2 port) delivers ~2x faster 32K–128K prompt prefill and token generation on Apple Silicon while natively serving both OpenAI and Anthropic HTTP endpoints and reading `.gguf` files or MLX folders, yet `nearGPU` has no first-class `splash` engine backend (`splash serve` with persistent SSD prefix caching, multi-stream `--decode-gap 5000`, `--strict-thinking auto`, draft model mounting, and `POST /v1/memory/release` soft-unload).
2. **Supervisor Stream Timeouts, Cache Drain, Cancellation & Prompt Determinism**: `reqwest`'s 300-second total-response timeout cuts off active streams after 5 minutes; fixed 120s/180s cold-start ceilings fail first-boot shader/ANE compilation and large weight pulls; immediate `SIGKILL` (`child.kill()`) prevents `llama-server --cache-disk` and `splash --persistent-cache` from flushing prefix state on scale-to-zero; aborted client streams keep running on tunnelled GPUs; `serde_json` key alphabetization mutates tool-schema key order when injecting `stream_options`; and sticky prefix hashing changes between turns 1 and 2 on Anthropic-format requests when `system` lives outside `messages`.
3. **Cloud Worker Reachability, Instance ID Reaping & RunPod v2 Migration**: Cloud worker containers default to registering `http://127.0.0.1:<port>` with a synthetic `local-<uuid>` `provider_instance_id` (causing the Gateway to lose the real cloud provider instance ID needed for idle termination), `infra/containers/worker-cuda.Dockerfile` uses unpinned floating `llama.cpp` tags without `WORKER_USE_TUNNEL=1`, and `RunPodProvider` targets the retired `https://rest.runpod.io/v1` API instead of `https://api.runpod.io/v2`.

## What Changes

- **Opt-In `splash` Engine Backend Across Catalog, Protocol, Worker & CLI**:
  - Extend `EngineKind` (`packages/db`, `apps/control-plane`, `crates/protocol`, `crates/node-agent`, `packages/cli`) with `"splash"` (`EngineKind::Splash`), keeping `"llama-server"` as the default engine.
  - Add `SplashBackend` (`SPLASH_BIN`, defaulting to `splash`) in `crates/node-agent/src/engine.rs` launching `splash serve --model <weights_path> --served-model-name <model_id> --host 127.0.0.1 --port <port> --max-context <context_length>` with supervised defaults (`--persistent-cache` backed by a `0700` cache directory, `--decode-gap 5000`, `--strict-thinking auto`), synced `--draft-model <draft_path>` when a draft S3 URI is configured, `extraArgs` pass-through, and optional `SPLASH_SOFT_RELEASE=1` idle weight release via `POST /v1/memory/release`.
- **Supervisor Long-Context Streaming, Graceful Cache Shutdown, Request Cancellation & Prefix Fidelity**:
  - Replace total-response `reqwest` `.timeout(300s)` in `crates/gateway` and `crates/node-agent` with header/connect timeouts plus per-chunk idle read timeouts (`UPSTREAM_STREAM_IDLE_TIMEOUT_SEC`, default `300` seconds of *silence* rather than total wall-clock stream duration), and make standby spawn, engine readiness, and cold-start acquire timeouts configurable (`STANDBY_SPAWN_TIMEOUT_SEC`, `ENGINE_READY_TIMEOUT_SEC`, `COLD_START_TIMEOUT_SEC`, `ENGINE_STOP_TIMEOUT_SEC`).
  - Upgrade `SpawnedLocalEngine::stop` (and worker daemon shutdown) to send `SIGTERM` first and wait up to `ENGINE_STOP_GRACE_SEC` (default `12` seconds) before falling back to `SIGKILL` so `llama-server --cache-disk` and `splash --persistent-cache` flush prompt caches cleanly to disk before freeing GPU memory.
  - Add `GatewayToNodeFrame::CancelHttpRequest { stream_id }` so dropping a client HTTP/SSE connection immediately aborts the in-flight upstream `reqwest` task on the tunnelled worker and frees its KV slot.
  - Enable `serde_json`'s `preserve_order` feature across workspace crates so `prepare_upstream_body` preserves exact client JSON key ordering inside `tools` and `messages`, and refine `compute_prefix_hash` so Anthropic-format multi-turn conversations hash `tools` + `system` + the initial user turn consistently across turn 1 and turn 2+.
- **Cloud Worker Tunnel/Reaping Safety, Pinned CUDA Container & RunPod REST v2**:
  - Preserve the authoritative `InstanceHandle.instance_id` returned by `ComputeProvider::spawn` in `ScaleToZeroCoordinator` when correlating `join_token` registrations (handling both pre- and post-spawn registration races and `EphemeralHello` tunnel registrations) so idle reaping and lease persistence always record the real cloud provider instance ID.
  - Set `WORKER_USE_TUNNEL=1` and pin `ghcr.io/ggml-org/llama.cpp` build tags (`b13597` via `ARG LLAMA_CPP_TAG=b13597`) in `infra/containers/worker-cuda.Dockerfile`, and inject `WORKER_USE_TUNNEL=1` across cloud container drivers (`RunPodProvider`, `AkashProvider`, `PrimeIntellectProvider`, and EC2 Docker `cloud-init` fallback while keeping native host execution intact for `neargpu-local-reconciler`).
  - Migrate `RunPodProvider` (`crates/provisioner/src/runpod.rs`, `crates/provisioner/src/lib.rs`) from retired `https://rest.runpod.io/v1` to `https://api.runpod.io/v2` (`POST /pods` with `image`, `gpu: { id, count }`, `disk`, and `env`, `GET /pods/{id}`, `DELETE /pods/{id}`).

## Capabilities

### New Capabilities

_(None — all changes extend existing platform capabilities.)_

### Modified Capabilities

- `control-plane`: Accept `"splash"` as a valid model `engine` across `POST /api/v1/models` and `PATCH /api/v1/models/:id` and return `engine: "splash"` in resolved deployment topologies.
- `inference-gateway`: Enforce per-chunk stream silence timeouts instead of a 300-second total wall-clock stream cap, make cold-start/standby/stop timeouts configurable, propagate `CancelHttpRequest` over `/internal/tunnel` when clients disconnect, preserve JSON key ordering when rewriting upstream bodies, keep Anthropic `system` prefix hashes stable across turns, and preserve authoritative `ComputeProvider::spawn` instance IDs for cloud worker leases and idle termination.
- `worker-runtime`: Add `SplashBackend` (`splash serve` with `0700` persistent cache directory, `--decode-gap 5000`, `--strict-thinking auto`, S3-synced `--draft-model`, and optional `/v1/memory/release` soft-unload), graceful `SIGTERM`-then-`SIGKILL` engine shutdown, per-chunk upstream stream idle timeouts, and `CancelHttpRequest` stream abortion.
- `provider-orchestration`: Migrate `RunPodProvider` to RunPod REST API v2 (`https://api.runpod.io/v2`), inject `WORKER_USE_TUNNEL=1` in cloud container launch specs, and pin CUDA `llama.cpp` container build tags with `WORKER_USE_TUNNEL=1` in `worker-cuda.Dockerfile`.
- `operator-cli`: Accept `--engine splash` on `ngpu models push` and `ngpu models update` and update CLI usage and reference documentation.

## Impact

- **Database & Control Plane (`packages/db`, `apps/control-plane`)**: Adds `"splash"` to `ModelEngine` union and Zod schemas (stored in existing `text` column; zero destructive SQL migration).
- **Protocol, Gateway & Provisioner (`Cargo.toml`, `crates/protocol`, `crates/gateway`, `crates/provisioner`)**: Enables `serde_json` `preserve_order` (`indexmap` already present in `Cargo.lock`), adds `EngineKind::Splash` and `GatewayToNodeFrame::CancelHttpRequest`, preserves provider-returned `instance_id` on `PendingJoin`/`WarmWorker`, replaces total-body stream timeout with per-chunk silence timeout, and updates `RunPodProvider` + cloud container `WORKER_USE_TUNNEL=1` env injection.
- **Worker Runtime & Container (`crates/node-agent`, `infra/containers/worker-cuda.Dockerfile`)**: Adds `SplashBackend`, Unix `SIGTERM` graceful stop with timeout fallback to `SIGKILL`, `CancelHttpRequest` task abort map, per-chunk silence timeout, and pinned `llama.cpp` CUDA tags (`b13597`).
- **CLI, Docs & Offline Verification (`packages/cli`, `docs/`, `AGENTS.md`, `scripts/e2e-offline.ts`)**: Updates `--engine splash` flags, timeout/Splash environment variable reference, cloud RunPod v2 docs, and offline unit/integration/E2E tests.
