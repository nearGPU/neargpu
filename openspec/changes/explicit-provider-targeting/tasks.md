# Tasks

## 1. Control Plane Provider-Filtered Topology & Key Pinning

- [x] 1.1 Support optional `?providerId=<id>` filtering (including multi-deployment matching, hybrid fallback promotion with merged S3 credentials, and `404` on unconfigured provider targets) on `GET /internal/deployments/:modelId` and optional validated `providerId` pinning on `POST /api/v1/keys`, `GET /api/v1/keys`, and `POST /internal/verify-key` in `apps/control-plane` (`src/keys.ts`, `src/app.ts`), add Control Plane unit tests in `apps/control-plane/src/control-plane.test.ts`, and document the updated endpoints in `docs/api-reference.md`, verifying `bun run check` passes

## 2. Gateway Explicit Provider Routing, Pool Isolation & Model Discovery

- [ ] 2.1 Implement `model@provider` > `x-ngpu-provider` > key-pinned `providerId` target resolution, `allowedModels` target authorization, upstream `"model"` payload rewriting, provider-isolated warm worker selection and per-target single-flight provisioning, `node://<nodeId>` / `node_id` standby tunnel matching, and `<modelId>@<providerId>` expansion on `GET /v1/models` in `crates/gateway` (`src/auth_cache.rs`, `src/proxy.rs`, `src/coordinator.rs`, `src/tunnel.rs`), add Rust unit and integration tests covering concurrent multi-provider routing and unauthorized target rejection, and document harness provider selection in `docs/harnesses.md`, verifying `bun run check` passes

## 3. Operator CLI & Benchmark Runner Provider Targeting

- [ ] 3.1 Add `--provider <providerId>` to `ngpu keys create` and pinned-provider display in `ngpu keys list` in `packages/cli`, add `--provider <providerId>` (scoped key pinning, manual `--api-key` `model@provider` fallback, and scorecard `providerId` attribution) in `packages/bench`, add unit tests in `packages/cli` and `packages/bench`, and document CLI key pinning and per-provider benchmarking in `docs/benchmarks.md` and `docs/developer-guide.md`, verifying `bun run check` passes

## 4. Offline End-to-End Multi-Provider Targeting Verification

- [ ] 4.1 Extend `scripts/e2e-offline.ts` to verify that a single catalog model (`qwen-hybrid`) can be routed explicitly to both `mac-standby-e2e` (over `/internal/tunnel`) and `local-aws-emulator` (emulated EC2) via `model@provider`, `x-ngpu-provider`, and a provider-pinned `ngpu_sk_...` harness key while advertising `<modelId>@<providerId>` on `GET /v1/models`, verifying `bun run check` and `bun run e2e:offline` pass

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `explicit-provider-targeting` once all atomic task commits are reviewed and verified.
