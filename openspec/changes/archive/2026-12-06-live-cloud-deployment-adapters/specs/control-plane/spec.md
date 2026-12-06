# Spec Delta

## ADDED Requirements

### Requirement: Encrypted Provider Credential Storage and Registration
The control plane SHALL allow authenticated operators to register compute providers and deployments via `POST /api/v1/providers` and `POST /api/v1/deployments`, encrypting provider API credentials at rest with AES-256-GCM before storing `encrypted_credentials` and redacting secrets from public `GET /api/v1/providers` responses.

#### Scenario: Registering a cloud GPU provider with secret credentials
- **WHEN** an authenticated operator posts provider credentials to `POST /api/v1/providers`
- **THEN** the control plane SHALL persist AES-256-GCM ciphertext in `compute_providers.encrypted_credentials` and omit raw credentials from `GET /api/v1/providers`

## MODIFIED Requirements

### Requirement: Deployment Topology Resolution and Usage Ledger
The control plane SHALL resolve complete deployment, model, engine configuration, decrypted compute provider credentials, and optional S3/R2 storage endpoint overrides for a target `modelId` via `GET /internal/deployments/:modelId`, and persist cold-start and token telemetry via `POST /internal/usage`.

#### Scenario: Gateway queries deployment topology during cold start
- **WHEN** the gateway requests `GET /internal/deployments/qwen-coder` with a valid `x-internal-secret` header
- **THEN** the control plane SHALL return the deployment scaling bounds, idle timeout, S3 weight URI, S3/R2 storage endpoint override, engine parameters, target compute provider endpoint, and decrypted provider runtime credentials
