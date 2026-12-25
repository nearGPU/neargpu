# Spec Delta

## ADDED Requirements

### Requirement: Splash Engine Catalog Validation and Topology Resolution
The control plane SHALL accept `"splash"` as a valid model `engine` on `POST /api/v1/models` and `PATCH /api/v1/models/:id` alongside `"llama-server"`, `"mistral-rs"`, and `"mlx"`, keeping `"llama-server"` as the default when `engine` is omitted, and SHALL return `engine: "splash"` on `GET /api/v1/models` and `GET /internal/deployments/:modelId`.

#### Scenario: Registering and resolving an opt-in Splash catalog model
- **WHEN** an authenticated operator registers or updates a model with `engine: "splash"` and a deployment binds that model to a standby Mac provider
- **THEN** the control plane SHALL persist `engine: "splash"` and return `engine: "splash"` with any configured `speculativeDecoding.draftModelS3Uri` and `extraArgs` on `GET /internal/deployments/:modelId`
