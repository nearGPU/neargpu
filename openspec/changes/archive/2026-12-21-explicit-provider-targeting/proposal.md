# Proposal

## Why

Operators running hybrid topologies—such as one or more standby Apple Silicon Macs alongside cloud GPU providers like AWS EC2 or RunPod—currently have to rely on automatic failover order or register duplicate catalog model IDs whenever they want to run a specific session on a chosen backend or pin different coding harnesses (`OpenCode`, `Pi`, `fx`) to separate GPUs concurrently. First-class explicit provider targeting lets a single catalog model (`qwen-coder`) be routed on demand to any configured GPU backend via model selector (`qwen-coder@mac-studio`), request header (`x-ngpu-provider`), or per-harness API key pinning without duplicating model metadata or colliding warm worker pools.

## What Changes

- **Provider-Filtered Deployment Resolution (`apps/control-plane`)**: Extend `GET /internal/deployments/:modelId` with an optional `?providerId=<id>` query parameter that resolves either a dedicated deployment bound to `<providerId>` or promotes `<providerId>` when listed in a hybrid deployment's `fallbackProviderIds`, returning `404 Not Found` when no deployment authorizes that `(modelId, providerId)` pair while preserving default resolution when `providerId` is omitted.
- **Per-Key Provider Pinning (`apps/control-plane`)**: Accept an optional validated `providerId` on `POST /api/v1/keys`, persist it inside `apikey.metadata` without altering Better Auth table columns, expose `providerId` on `GET /api/v1/keys`, and return `providerId` from `POST /internal/verify-key` so each coding harness can hold a dedicated `ngpu_sk_...` key pinned to its own GPU backend while sending bare `"model": "qwen-coder"`.
- **Gateway Explicit Target Resolution, Slot Isolation & Model Listing (`crates/gateway`)**:
  - Resolve an optional target provider on `/v1/chat/completions`, `/v1/messages`, and `/v1/messages/count_tokens` using deterministic precedence: inline `model@provider` selector > `x-ngpu-provider` HTTP header > API key's pinned `providerId` > default deployment topology.
  - Rewrite upstream `"model"` payloads back to the base catalog `modelId` before proxying to `llama-server` or `mistral-rs`, and attribute usage telemetry to the base `modelId` and active worker/deployment.
  - Isolate `ScaleToZeroCoordinator` warm worker slots, `PendingJoin` registrations, and persisted `worker_leases` startup reconciliation by `(model_id, target_provider)` so concurrent harnesses targeting `qwen-coder@mac-studio` and `qwen-coder@aws-ec2` wake and reuse separate GPU workers, and support targeting specific standby `remote-node` machines via `node://<nodeId>` provider endpoints or matching `node_id`.
  - Expand `GET /v1/models` to advertise authorized `<modelId>@<providerId>` entries alongside base `<modelId>` entries so interactive `/model` pickers in `OpenCode`, `Pi`, and `fx` expose every configured GPU backend out of the box.
- **Operator CLI & Benchmark Runner Provider Targeting (`packages/cli`, `packages/bench`)**: Add `--provider <providerId>` to `ngpu keys create` (and display pinned providers in `ngpu keys list`), and add `--provider <providerId>` to `@neargpu/bench` (`bun run bench --provider <providerId>`) so benchmark runs pin their scoped `ngpu_sk_...` key to the requested backend across all harness adapters and record `providerId` in `scorecard.json` and `scorecard.md`.
- **Non-Goals**:
  - Cross-provider distributed tensor parallelism splitting a single inference forward pass across separate machines over WAN links.
  - Allowing unprivileged callers to target arbitrary unregistered or unconfigured providers that are not bound to a deployment for the requested model.
  - Breaking backward compatibility for existing single-deployment `modelId` requests, keys without `providerId`, or pooled `remote-node` standby topologies.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `control-plane`: Support optional `?providerId=<id>` filtering on `GET /internal/deployments/:modelId` across multi-deployment and hybrid fallback topologies, and support optional `providerId` pinning on `POST /api/v1/keys`, `GET /api/v1/keys`, and `POST /internal/verify-key`.
- `inference-gateway`: Resolve explicit provider targets via `model@provider`, `x-ngpu-provider`, and key-pinned `providerId`, rewrite upstream `"model"` fields to base `modelId`, isolate coordinator worker slots by `(model_id, target_provider)` with node-aware `remote-node` claiming, and advertise `<modelId>@<providerId>` targets in `GET /v1/models`.
- `operator-cli`: Accept `--provider <providerId>` on `ngpu keys create` and display pinned provider bindings in `ngpu keys list`.
- `agentic-benchmarking`: Accept `--provider <providerId>` on `@neargpu/bench`, pin per-run scoped benchmark API keys to the target provider so external CLI harnesses route cleanly, and record `providerId` in benchmark scorecards.

## Impact

- **Control Plane (`apps/control-plane`)**: `src/keys.ts`, `src/app.ts`, and `src/control-plane.test.ts`.
- **Inference Gateway (`crates/gateway`)**: `src/auth_cache.rs`, `src/proxy.rs`, `src/coordinator.rs`, `src/tunnel.rs`, and integration tests.
- **Operator CLI & Benchmark Runner (`packages/cli`, `packages/bench`)**: `packages/cli/src/cli.ts`, `packages/bench/src/{types,cli,runner,scorecard}.ts`, unit tests, and operator/developer documentation (`docs/api-reference.md`, `docs/harnesses.md`, `docs/benchmarks.md`, `docs/developer-guide.md`).
- **End-to-End Offline Verification (`scripts/e2e-offline.ts`)**: Verify concurrent routing of a single catalog model across both a standby Metal WebSocket tunnel provider and a local `aws/aws-emulator` EC2 provider via `model@provider` and key-pinned `ngpu_sk_...` tokens.
