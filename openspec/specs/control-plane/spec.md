# control-plane Specification

## Purpose
Provides a hosting-portable control plane for user/organization authentication, scoped inference API key lifecycle, model and provider catalogs, deployment topology resolution, and token usage persistence across offline embedded PostgreSQL and serverless cloud PostgreSQL.

## Requirements

### Requirement: Portable PostgreSQL Persistence
The database layer SHALL expose a unified Drizzle PostgreSQL schema capable of running against embedded PGlite storage when `DATABASE_URL` specifies a local path or `memory://`, and against Neon serverless PostgreSQL when `DATABASE_URL` specifies a `postgres://` or `postgresql://` connection string.

#### Scenario: Offline schema bootstrap with PGlite
- **WHEN** the control plane initializes with `DATABASE_URL=memory://` or a local filesystem directory without network connectivity
- **THEN** it SHALL initialize all authentication, provider, model, deployment, and usage tables in PGlite using the same PostgreSQL column definitions used in cloud deployments

### Requirement: Scoped Harness API Key Issuance and Verification
The control plane SHALL authenticate operators via Better Auth (`bearer`, `organization`, and `deviceAuthorization` plugins) and allow authenticated users to issue SHA-256 hashed `ngpu_sk_` API keys scoped to allowed model IDs.

#### Scenario: Issuing and verifying a model-scoped API key
- **WHEN** an authenticated user calls `POST /api/v1/keys` with `allowedModels: ["qwen-coder"]` and the gateway subsequently posts that raw token to `POST /internal/verify-key` with a valid internal secret
- **THEN** the control plane SHALL store only the SHA-256 digest in PostgreSQL and return `valid: true` along with `allowedModels: ["qwen-coder"]`

#### Scenario: Rejecting invalid or unauthenticated tokens
- **WHEN** `POST /internal/verify-key` is called with an unknown or revoked `ngpu_sk_` key
- **THEN** the control plane SHALL return `valid: false`

### Requirement: Deployment Topology Resolution and Usage Ledger
The control plane SHALL resolve complete deployment, model, engine configuration, decrypted compute provider credentials, and optional S3/R2 storage endpoint overrides for a target `modelId` via `GET /internal/deployments/:modelId`, and persist cold-start, time-to-first-token (`ttftMs`), and token telemetry via `POST /internal/usage`.

#### Scenario: Gateway queries deployment topology during cold start
- **WHEN** the gateway requests `GET /internal/deployments/qwen-coder` with a valid `x-internal-secret` header
- **THEN** the control plane SHALL return the deployment scaling bounds, idle timeout, S3 weight URI, S3/R2 storage endpoint override, engine parameters, target compute provider endpoint, and decrypted provider runtime credentials

### Requirement: Encrypted Provider Credential Storage and Registration
The control plane SHALL allow authenticated operators to register compute providers and deployments via `POST /api/v1/providers` and `POST /api/v1/deployments`, encrypting provider API credentials at rest with AES-256-GCM before storing `encrypted_credentials` and redacting secrets from public `GET /api/v1/providers` responses.

#### Scenario: Registering a cloud GPU provider with secret credentials
- **WHEN** an authenticated operator posts provider credentials to `POST /api/v1/providers`
- **THEN** the control plane SHALL persist AES-256-GCM ciphertext in `compute_providers.encrypted_credentials` and omit raw credentials from `GET /api/v1/providers`

### Requirement: Filterable Usage Querying and TTFT Persistence
The control plane SHALL persist `ttft_ms` on `usage_events` via idempotent schema migration, accept `ttftMs` on `POST /internal/usage`, and support optional `apiKeyId`, `modelId`, and `limit` query parameters on `GET /api/v1/usage`.

#### Scenario: Filtering usage telemetry by scoped benchmark API key
- **WHEN** a benchmark runner queries `GET /api/v1/usage?apiKeyId=key-bench-1&limit=100`
- **THEN** the control plane SHALL return only `usage_events` rows matching `api_key_id = 'key-bench-1'` up to 100 rows, including `promptTokens`, `completionTokens`, `ttftMs`, `coldStartMs`, and `totalLatencyMs`

### Requirement: Fallback Provider Topologies and Persistent Worker Leases
The control plane SHALL accept `"remote-node"` providers, store `fallbackProviderIds` and `maxConcurrentPerWorker` on deployments, return decrypted ordered `fallbackProviders` alongside the primary provider on `GET /internal/deployments/:modelId`, and expose `x-internal-secret`-protected `GET /internal/leases`, `POST /internal/leases`, and `DELETE /internal/leases/:workerId` endpoints backed by PostgreSQL.

#### Scenario: Resolving ordered fallback providers and persisting a worker lease
- **WHEN** a deployment is registered with `providerId: "mac-studio"` and `fallbackProviderIds: ["runpod-prod"]` and the gateway queries `GET /internal/deployments/:modelId` and posts an active lease to `POST /internal/leases`
- **THEN** the control plane SHALL return both the primary and fallback provider records and persist the lease until `DELETE /internal/leases/:workerId` is called

### Requirement: API Key Listing and Revocation
The control plane SHALL allow authenticated operators to list their issued `ngpu_sk_` API keys with secret hashes redacted via `GET /api/v1/keys` and revoke a key via `DELETE /api/v1/keys/:id`.

#### Scenario: Revoking an active harness API key
- **WHEN** an authenticated operator calls `DELETE /api/v1/keys/:id` for one of their keys and the gateway subsequently verifies that raw token via `POST /internal/verify-key`
- **THEN** the control plane SHALL disable the key and return `valid: false`
