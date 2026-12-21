# Design

## Context

See `proposal.md` for motivation and the delta specs for behavioral requirements. Today `nearGPU` binds deployments to `(model_id, provider_id, fallback_provider_ids)` in PostgreSQL, but two assumptions prevent callers from choosing a specific GPU backend on demand for a shared catalog model:

1. `GET /internal/deployments/:modelId` (`apps/control-plane/src/app.ts`) runs `.where(eq(deployments.modelId, modelId)).limit(1)` without a provider filter, and `apikey.metadata` (`apps/control-plane/src/keys.ts`) records `{ organizationId, allowedModels }` without an optional provider pin.
2. `ScaleToZeroCoordinator` (`crates/gateway/src/coordinator.rs`) matches any warm worker in `ModelSlot` for `model_id` regardless of `provider_record.id`, `proxy_inference_request` (`crates/gateway/src/proxy.rs`) forwards raw `"model"` strings unchanged to upstream `llama-server` (`--alias <base_model_id>`), and `TunnelRegistry::claim_and_spawn_standby` (`crates/gateway/src/tunnel.rs`) picks the first idle connected standby node rather than matching a targeted `remote-node` ID.

## Goals / Non-Goals

**Goals:**
- Allow callers and coding harnesses to target an explicit GPU backend for any catalog model via inline `model@provider`, `x-ngpu-provider` request header, or per-key `providerId` pinning while keeping bare `modelId` requests 100% backward compatible.
- Prevent cross-provider warm worker collisions when two harnesses concurrently target different backends for the same `modelId`, while sharing an already-warm worker when bare `modelId` and `modelId@primaryProvider` resolve to the same active provider.
- Preserve offline end-to-end testability across standby WebSocket tunnel workers and `aws/aws-emulator` without any Better Auth schema breaking changes.

**Non-Goals:**
- Cross-node distributed inference across separate providers for a single request.
- Arbitrary ad-hoc provider execution outside deployments configured by an authenticated operator.

## Decisions

### 1. Target Precedence, Authorization, and Upstream Payload Rewriting

- **Decision**: Parse incoming `"model"` strings in `crates/gateway/src/proxy.rs` via `split_once('@')` into `(base_model_id, inline_provider_id)` (rejecting empty segments such as `"qwen-coder@"` or `"@mac-studio"` with HTTP `400 Bad Request`). Resolve `target_provider_id: Option<String>` in strict order:
  1. Inline `model@<providerId>` selector
  2. `x-ngpu-provider` HTTP header (trimmed non-empty value)
  3. Authenticated API key's pinned `providerId` from `ValidatedCaller`
  4. `None` (default deployment topology with normal ordered failover)
- **Authorization (`ValidatedCaller::can_access_target`)**: An API key's `allowedModels` permits `(base_model_id, target_provider_id)` when `allowedModels` contains `"*"`, `base_model_id`, or (when `target_provider_id` is `Some(p)`) `"{base_model_id}@{p}"`. Consequently, a key scoped to `["qwen-coder"]` with pinned `providerId: "mac-studio"` defaults bare `"qwen-coder"` to `mac-studio` while still permitting an explicit `@aws-ec2` override, whereas a key scoped to `["qwen-coder@mac-studio"]` strictly enforces `mac-studio` and rejects other providers with `403 Forbidden`.
- **Upstream Rewrite & Telemetry**: Whenever the incoming `"model"` differs from `base_model_id` (i.e. `model@provider` was supplied), `prepare_upstream_body` rewrites `payload["model"] = Value::String(base_model_id)` before forwarding bytes to `llama-server` or `mistral-rs`, and `record_usage_async` logs `base_model_id` alongside the worker's `deployment_id` and `worker_id`.
- **Alternatives Considered**: Booting separate `llama-server` instances with `--alias qwen-coder@mac-studio`. Rejected because a single warm worker could not serve both bare `qwen-coder` and `qwen-coder@mac-studio` requests without restarting the engine.

### 2. Multi-Deployment and Hybrid-Fallback Topology Resolution (`GET /internal/deployments/:modelId`)

- **Decision**: Extend `GET /internal/deployments/:modelId` with optional query parameter `?providerId=<id>`:
  - Fetch all deployment rows for `modelId` ordered deterministically by `createdAt` / `id`.
  - When `providerId` is omitted, keep existing behavior (select the first deployment row and return its primary `provider` plus ordered `fallbackProviders`).
  - When `providerId` is provided:
    1. Prefer a deployment row where `deployment.providerId === targetProviderId`.
    2. Otherwise, match a deployment row whose `fallbackProviderIds` contains `targetProviderId` and promote `targetProviderId` to the returned primary `provider`.
    3. Return `fallbackProviders: []` on explicit provider resolution so the Gateway never silently fails over to a different backend when the caller explicitly requested `providerId`, while still merging deployment-level fallback S3 credentials (`s3EndpointUrl`, `s3Region`, `s3AccessKeyId`, `s3SecretAccessKey`) onto the returned `provider` record so `remote-node` workers without standalone S3 credentials continue to pull weights from the deployment's object store.
    4. Return HTTP `404 Not Found` if no deployment for `modelId` configures `targetProviderId` (or if that provider is disabled/missing).
- **Alternatives Considered**: Requiring operators to create a separate deployment row for every fallback provider before using `model@provider`. Supporting both dedicated per-provider deployments and fallback promotion lets single-deployment hybrid setups (`providerId: "mac-studio", fallbackProviderIds: ["aws-ec2"]`) immediately use `qwen-coder@mac-studio` and `qwen-coder@aws-ec2` with zero extra configuration, while also allowing distinct `instanceType` / `loraAdapters` via separate deployment rows.

### 3. Backward-Compatible API Key Metadata Pinning

- **Decision**: Store optional `providerId: string | null` inside the existing JSON `apikey.metadata` payload (`{ organizationId, allowedModels, providerId }`) in `apps/control-plane/src/keys.ts`. Validate `providerId` against `compute_providers` on `POST /api/v1/keys` (returning `400 Bad Request` if unknown), surface `providerId: string | null` on `GET /api/v1/keys` and `POST /internal/verify-key`, and cache `provider_id: Option<String>` in `AuthVerifier` (`crates/gateway/src/auth_cache.rs`).
- **Alternatives Considered**: Adding a dedicated column to Better Auth's `apikey` table. Rejected to keep Better Auth's managed schema untouched and avoid migration friction across existing PGlite and Neon databases.

### 4. Provider-Aware Worker Pool Isolation and Targeted Standby Node Claiming

- **Decision**: Keep `ScaleToZeroCoordinator::slots` indexed by `base_model_id`, and filter `ModelSlot::workers` + track single-flight provisioning state per target key (`Option<String>`, where `None` is default routing and `Some(provider_id)` is explicit provider targeting):
  - When `target_provider` is `Some(p)`, `has_warm_worker` and `acquire_worker` consider only warm workers in `ModelSlot` where `w.provider_record.id == p`, and track `provisioning_by_target`, `max_replicas_by_target`, and `last_error_by_target` keyed by `Some(p)`. `PendingJoin` stores `target_provider: Option<String>` so `register_node` and join-timeout watchdogs decrement the matching target's provisioning counter.
  - When `target_provider` is `None`, `ModelSlot` records `default_primary_provider_id: Option<String>` from the default deployment topology; `acquire_worker` prefers warm workers matching `default_primary_provider_id` before falling back to other warm workers for `model_id` (preserving normal failover while preventing an ad-hoc `@aws-ec2` worker from hijacking default traffic away from a warm primary Mac).
  - Conversely, if default `qwen-coder` already woke `mac-studio` (`w.provider_record.id == "mac-studio"`), a subsequent `qwen-coder@mac-studio` request immediately reuses that warm worker instead of attempting a second conflicting engine spawn on the same single-GPU Mac.
  - In `TunnelRegistry::claim_and_spawn_standby` (`crates/gateway/src/tunnel.rs`), accept the candidate `ProviderRecord`: if `candidate.endpoint_url` uses `node://<nodeId>`, strictly require `node.node_id == <nodeId>`; otherwise prefer an idle standby node with `node.node_id == candidate.id` before falling back to any idle connected standby node with sufficient VRAM.
- **Alternatives Considered**: Keying `ScaleToZeroCoordinator::slots` strictly by raw request string (`"qwen-coder"` vs `"qwen-coder@mac-studio"`). Rejected because `"qwen-coder"` and `"qwen-coder@mac-studio"` would split into separate slots and attempt to double-claim a single-GPU standby Mac, and startup `reconcile_persisted_leases` would have ambiguous slot membership.

### 5. `/v1/models` Target Discovery and Benchmark Key Pinning

- **Decision**:
  - In `handle_list_models` (`crates/gateway/src/proxy.rs`), fetch `/api/v1/models` and `/api/v1/deployments` (treating `/api/v1/deployments` failure gracefully by still emitting base models). Emit each authorized base `<modelId>` plus deduplicated `<modelId>@<providerId>` entries for every primary and fallback `providerId` configured on deployments for `<modelId>` that satisfy `caller.can_access_target(model_id, Some(provider_id))`.
  - In `@neargpu/bench` (`packages/bench`), add `--provider <providerId>` (`providerId?: string` on `BenchmarkRunConfig` and `BenchmarkScorecard`). When `@neargpu/bench` provisions its per-run scoped `ngpu_sk_...` key, pass `providerId` to `POST /api/v1/keys` so external CLI subprocesses (`opencode`, `pi`, `fx`) route to `<providerId>` transparently while using bare `modelId`; if the operator supplied `--api-key` manually alongside `--provider`, qualify `effectiveModelId` as `<modelId>@<providerId>` for harness execution while still querying telemetry by `apiKeyId` / base `modelId`.

## Risks / Trade-offs

- **[Risk] Explicit provider target bypasses automatic failover when that provider is offline** → **Mitigation**: Intentional and documented behavior—explicit targeting (`@mac-studio` or `--provider mac-studio`) means "run on this backend or fail clearly with `503 Service Unavailable`", whereas omitting a provider target preserves ordered hybrid failover.
- **[Risk] Multiple `remote-node` Macs sharing generic node IDs** → **Mitigation**: Support explicit `node://<nodeId>` binding on `compute_providers.endpoint_url` (paired with `ngpu node join --node-id <nodeId>`) while keeping unconfigured `endpoint_url` backward compatible with pooled standby selection.

## Migration Plan

1. No destructive SQL migration is required: `deployments` already allows multiple rows per `model_id` (keyed by primary key `deployments.id`), and `apikey.metadata` parses missing `providerId` fields as `null`.
2. Deploy Control Plane update first (backward compatible with existing Gateway requests without `?providerId=`), followed by Gateway, CLI, and benchmark runner updates.
