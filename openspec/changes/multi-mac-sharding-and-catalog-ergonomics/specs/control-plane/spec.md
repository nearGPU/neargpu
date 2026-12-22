# Spec Delta

## ADDED Requirements

### Requirement: Idempotent Local Dev-Key Bootstrap
When `SEED_LOCAL_DEFAULTS` is enabled, the control plane SHALL check whether an API key row matching the configured bootstrap key's SHA-256 digest already exists before inserting, preserving any existing row's `enabled` state across restarts.

#### Scenario: Preserving a revoked local bootstrap key across restarts
- **WHEN** `seedDefaultLocalCatalog` seeds the bootstrap dev key, an operator revokes that key via `DELETE /api/v1/keys/:id`, and `seedDefaultLocalCatalog` runs again on restart
- **THEN** no duplicate `apikey` row SHALL be inserted and `POST /internal/verify-key` for the revoked bootstrap token SHALL continue returning `valid: false`

### Requirement: Model and Deployment Update and Deletion Routes
The control plane SHALL expose authenticated `PATCH /api/v1/models/:id`, `DELETE /api/v1/models/:id`, and `DELETE /api/v1/deployments/:id` endpoints, and SHALL accept `"draft-dflash2"` (requiring `draftModelS3Uri` and optional `draftSampling`) in `speculativeDecoding`.

#### Scenario: Updating model context length, extraArgs, and DFlash-2 draft config in place
- **WHEN** an authenticated operator calls `PATCH /api/v1/models/qwen-coder` updating `vramRequiredMb`, `engineConfig.contextLength`, `engineConfig.extraArgs`, and `speculativeDecoding: { mode: "draft-dflash2", draftModelS3Uri: "s3://inference-weights/dflash2.gguf", draftSampling: "probabilistic" }`
- **THEN** the control plane SHALL persist the merged model record (`200 OK`) and return the updated fields on `GET /api/v1/models` and `GET /internal/deployments/qwen-coder`

#### Scenario: Deleting deployments and models cleanly
- **WHEN** an authenticated operator calls `DELETE /api/v1/deployments/:id` or `DELETE /api/v1/models/:id`
- **THEN** the control plane SHALL remove the target record (`200 OK`, or `404 Not Found` if absent) while preserving historical `usage_events` rows
