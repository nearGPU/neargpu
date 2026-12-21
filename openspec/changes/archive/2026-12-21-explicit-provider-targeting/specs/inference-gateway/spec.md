# Spec Delta

## ADDED Requirements

### Requirement: Explicit Provider Target Precedence and Upstream Model Rewriting
The gateway SHALL resolve an optional target provider across `/v1/chat/completions`, `/v1/messages`, and `/v1/messages/count_tokens` using precedence inline `model@provider` > `x-ngpu-provider` header > API key pinned `providerId` > default deployment, authorize against `allowedModels`, and rewrite upstream `model` payloads to the base `modelId`.

#### Scenario: Routing an inline model@provider request and rewriting the upstream model field
- **WHEN** an authorized client sends `POST /v1/chat/completions` with `"model": "qwen-coder@local-aws-emulator"`
- **THEN** the gateway SHALL resolve deployment topology for `qwen-coder` on `local-aws-emulator`, forward `"model": "qwen-coder"` to the worker engine, and record usage against base `modelId: "qwen-coder"`

#### Scenario: Routing via a provider-pinned API key and overriding with x-ngpu-provider
- **WHEN** a coding harness authenticates with an API key pinned to `mac-studio` (`allowedModels: ["qwen-coder"]`) and sends `"model": "qwen-coder"` without override, and a second request adds `x-ngpu-provider: local-aws-emulator`
- **THEN** the first request SHALL route to `mac-studio` and the second request SHALL route to `local-aws-emulator`

#### Scenario: Rejecting a provider target excluded by model@provider key scoping
- **WHEN** a client authenticates with an API key whose `allowedModels` is `["qwen-coder@mac-studio"]` and requests `"model": "qwen-coder@local-aws-emulator"`
- **THEN** the gateway SHALL return HTTP `403 Forbidden` without triggering worker provisioning

### Requirement: Provider-Isolated Worker Pools and Targeted Standby Claiming
The gateway SHALL isolate warm worker pools, pending joins, and reconciled worker leases by `(modelId, providerId)` so concurrent requests targeting different providers for the same model wake and reuse separate workers, and SHALL match `node://<nodeId>` endpoints or matching `node_id` when claiming `remote-node` standby tunnels.

#### Scenario: Concurrent harnesses targeting standby Metal and emulated EC2 for the same model
- **WHEN** one harness requests `qwen-coder@mac-studio` while `qwen-coder@local-aws-emulator` is already warm
- **THEN** the gateway SHALL NOT route the `mac-studio` request to the `local-aws-emulator` worker and SHALL instead wake and route to a separate `mac-studio` worker

#### Scenario: Claiming a specific standby Mac among multiple connected tunnel nodes
- **WHEN** two standby nodes (`mac-studio` and `mac-mini`) are connected to `/internal/tunnel` and a `remote-node` provider configured with `endpointUrl: "node://mac-studio"` is targeted
- **THEN** the gateway SHALL dispatch `spawn` exclusively to the `mac-studio` standby tunnel

### Requirement: Provider-Qualified Model Discovery on GET /v1/models
In addition to authorized base model entries, `GET /v1/models` SHALL return `<modelId>@<providerId>` entries for each configured primary and fallback provider on active deployments authorized for the caller's API key.

#### Scenario: Listing base and provider-qualified model IDs for interactive harness pickers
- **WHEN** `qwen-coder` is deployed across `mac-studio` and `local-aws-emulator` and an authorized coding harness calls `GET /v1/models`
- **THEN** the response `data` array SHALL include `qwen-coder`, `qwen-coder@mac-studio`, and `qwen-coder@local-aws-emulator`
