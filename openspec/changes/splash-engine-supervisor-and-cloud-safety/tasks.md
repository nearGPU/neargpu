# Tasks

## 1. Control Plane, Schema & CLI Opt-In `"splash"` Engine Support

- [x] 1.1 Extend `ModelEngine` with `"splash"` in `packages/db/src/schema.ts` and `apps/control-plane/src/app.ts` (`POST /api/v1/models`, `PATCH /api/v1/models/:id`), accept `--engine splash` in `packages/cli/src/cli.ts`, add unit tests in `apps/control-plane/src/control-plane.test.ts` and `packages/cli/src/cli.test.ts`, and document `engine: "splash"` and `--engine splash` in `docs/api-reference.md`, verifying `bun run check` passes

## 2. Protocol, RunPod REST v2, Cloud Tunnel Environment & Pinned CUDA Container

- [x] 2.1 Enable `serde_json` `preserve_order` in workspace `Cargo.toml`, add `EngineKind::Splash` and `GatewayToNodeFrame::CancelHttpRequest` in `crates/protocol/src/lib.rs`, migrate `RunPodProvider` (`crates/provisioner/src/runpod.rs`, `crates/provisioner/src/lib.rs`) to `https://api.runpod.io/v2`, inject `WORKER_USE_TUNNEL=1` across cloud container launch specs (`RunPodProvider`, `AkashProvider`, `PrimeIntellectProvider`, `AwsEc2Provider` Docker `cloud-init`) and `infra/containers/worker-cuda.Dockerfile` (pinning `ARG LLAMA_CPP_TAG=b13597`), add Rust unit tests in `crates/protocol` and `crates/provisioner`, and update `docs/cloud-deployment.md` and `docs/api-reference.md`, verifying `bun run check` passes

## 3. Worker Runtime `SplashBackend`, Graceful `SIGTERM` Drain, Per-Chunk Idle Timeout & Stream Cancellation

- [ ] 3.1 Implement `SplashBackend` (`SPLASH_BIN`, `0700` persistent cache dir, `splash serve` with `--persistent-cache`, `--decode-gap 5000`, `--strict-thinking auto`, `--max-context`, `--draft-model`, `extraArgs`, and optional `SPLASH_SOFT_RELEASE=1` `POST /v1/memory/release`) in `crates/node-agent/src/engine.rs`, add graceful `SIGTERM`-then-`SIGKILL` `ENGINE_STOP_GRACE_SEC` shutdown, per-chunk `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC` silence timeout, and `CancelHttpRequest` stream task abortion in `crates/node-agent/src/{tunnel,main}.rs`, add unit and integration tests in `crates/node-agent`, and document `SPLASH_BIN`, `SPLASH_SOFT_RELEASE`, `ENGINE_READY_TIMEOUT_SEC`, `ENGINE_STOP_GRACE_SEC`, and `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC` in `docs/api-reference.md` and `docs/local-development.md`, verifying `bun run check` passes

## 4. Gateway Stream Silence Timeouts, Client-Disconnect Cancellation, Turn-Stable Prefix Hash & Authoritative Cloud Instance ID

- [ ] 4.1 Replace the 300-second total-stream cutoff with `UPSTREAM_HEADER_TIMEOUT_SEC` and per-chunk `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC` silence timeouts in `crates/gateway/src/{main,proxy,tunnel}.rs`, add configurable `COLD_START_TIMEOUT_SEC`, `STANDBY_SPAWN_TIMEOUT_SEC`, and `ENGINE_STOP_TIMEOUT_SEC`, emit `CancelHttpRequest` on client stream drop, make `compute_prefix_hash` turn-invariant across OpenAI and Anthropic (`system` + `messages`) requests while verifying `prepare_upstream_body` preserves JSON key ordering, preserve `ComputeProvider::spawn`'s authoritative `instance_id` on `WarmWorker` and `worker_leases`, add Rust unit and HTTP/WebSocket tests in `crates/gateway`, and update `docs/api-reference.md`, `docs/local-development.md`, and `AGENTS.md`, verifying `bun run check` passes

## 5. Offline End-to-End Splash Supervision, Graceful Cache Flush & Stream Cancellation Verification

- [ ] 5.1 Extend `scripts/e2e-offline.ts` to verify `--engine splash` standby execution (using a deterministic offline `SPLASH_BIN` stub verifying `0700` persistent cache permissions, supervised flags, streaming `/v1/chat/completions` & `/v1/messages`, and graceful `SIGTERM` cache flush on idle unload) and mid-stream client disconnect `CancelHttpRequest` propagation, verifying `bun run check` and `bun run e2e:offline` pass

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `splash-engine-supervisor-and-cloud-safety` once all atomic task commits are reviewed and verified.
