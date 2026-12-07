# Spec Delta

## ADDED Requirements

### Requirement: Filterable Usage Querying and TTFT Persistence
The control plane SHALL persist `ttft_ms` on `usage_events` via idempotent schema migration, accept `ttftMs` on `POST /internal/usage`, and support optional `apiKeyId`, `modelId`, and `limit` query parameters on `GET /api/v1/usage`.

#### Scenario: Filtering usage telemetry by scoped benchmark API key
- **WHEN** a benchmark runner queries `GET /api/v1/usage?apiKeyId=key-bench-1&limit=100`
- **THEN** the control plane SHALL return only `usage_events` rows matching `api_key_id = 'key-bench-1'` up to 100 rows, including `promptTokens`, `completionTokens`, `ttftMs`, `coldStartMs`, and `totalLatencyMs`

## MODIFIED Requirements

### Requirement: Deployment Topology Resolution and Usage Ledger
The control plane SHALL resolve complete deployment, model, engine configuration, decrypted compute provider credentials, and optional S3/R2 storage endpoint overrides for a target `modelId` via `GET /internal/deployments/:modelId`, and persist cold-start, time-to-first-token (`ttftMs`), and token telemetry via `POST /internal/usage`.

#### Scenario: Gateway queries deployment topology during cold start
- **WHEN** the gateway requests `GET /internal/deployments/qwen-coder` with a valid `x-internal-secret` header
- **THEN** the control plane SHALL return the deployment scaling bounds, idle timeout, S3 weight URI, S3/R2 storage endpoint override, engine parameters, target compute provider endpoint, and decrypted provider runtime credentials
