# Spec Delta

## ADDED Requirements

### Requirement: Provider-Filtered Deployment Topology Resolution
When `GET /internal/deployments/:modelId` includes a `providerId` query parameter, the control plane SHALL resolve a deployment whose primary `providerId` matches or promote that `providerId` when listed in `fallbackProviderIds` on a deployment for `modelId`, and SHALL return HTTP `404` when no deployment configures that provider.

#### Scenario: Resolving a dedicated deployment among multiple provider deployments for one model
- **WHEN** two deployments exist for `qwen-coder` (`providerId: "mac-studio"` and `providerId: "local-aws-emulator"`) and the gateway requests `GET /internal/deployments/qwen-coder?providerId=local-aws-emulator` with a valid internal secret
- **THEN** the control plane SHALL return the `local-aws-emulator` deployment topology and decrypted provider credentials with an empty `fallbackProviders` list

#### Scenario: Promoting a configured fallback provider on a hybrid deployment
- **WHEN** a single deployment for `qwen-coder` has `providerId: "mac-studio"` and `fallbackProviderIds: ["local-aws-emulator"]` and the gateway requests `GET /internal/deployments/qwen-coder?providerId=local-aws-emulator`
- **THEN** the control plane SHALL return `local-aws-emulator` as the primary `provider` with an empty `fallbackProviders` list so provisioning does not fail over to another backend

#### Scenario: Rejecting an unconfigured provider target for a model
- **WHEN** the gateway requests `GET /internal/deployments/qwen-coder?providerId=unconfigured-gpu` and no deployment for `qwen-coder` lists `unconfigured-gpu` as primary or fallback
- **THEN** the control plane SHALL return HTTP `404 Not Found`

### Requirement: Provider-Pinned Harness API Key Metadata
The control plane SHALL accept an optional validated `providerId` when issuing an API key via `POST /api/v1/keys`, return any pinned `providerId` in `GET /api/v1/keys`, and include `providerId` in `POST /internal/verify-key` responses.

#### Scenario: Issuing and verifying a provider-pinned harness API key
- **WHEN** an authenticated operator posts `allowedModels: ["qwen-coder"]` and `providerId: "mac-studio"` to `POST /api/v1/keys` for a registered provider and the gateway verifies the raw token via `POST /internal/verify-key`
- **THEN** the control plane SHALL return `valid: true`, `allowedModels: ["qwen-coder"]`, and `providerId: "mac-studio"`, and `GET /api/v1/keys` SHALL expose `providerId: "mac-studio"`

#### Scenario: Rejecting key issuance for an unregistered provider
- **WHEN** an authenticated operator calls `POST /api/v1/keys` with a `providerId` that does not exist in the provider catalog
- **THEN** the control plane SHALL reject the request with HTTP `400 Bad Request`
