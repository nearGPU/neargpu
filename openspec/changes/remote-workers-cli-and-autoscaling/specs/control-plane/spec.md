# Spec Delta

## ADDED Requirements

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
