# Spec Delta

## ADDED Requirements

### Requirement: MLX Engine Catalog and Gang Provider Topologies
The control plane SHALL accept `"mlx"` as a valid model `engine` on `POST /api/v1/models` alongside `"llama-server"` and `"mistral-rs"`, and SHALL validate `gang://<node0>,<node1>[,...][?transport=auto|jaccl|ring]` `endpointUrl` selectors on `"remote-node"` providers requiring at least two distinct member node IDs.

#### Scenario: Registering a Thunderbolt gang provider and an MLX catalog model
- **WHEN** an authenticated operator registers a `"remote-node"` provider with `endpointUrl: "gang://mac-studio-0,mac-studio-1?transport=auto"` and registers a model with `engine: "mlx"` and `vramRequiredMb: 98304`
- **THEN** the control plane SHALL persist both records (`201 Created`) and return the `gang://` `endpointUrl` and `engine: "mlx"` on `GET /internal/deployments/:modelId`

#### Scenario: Rejecting malformed gang:// selectors with fewer than two distinct nodes
- **WHEN** an authenticated operator calls `POST /api/v1/providers` with `kind: "remote-node"` and `endpointUrl: "gang://mac-only-one"` or duplicate node IDs `endpointUrl: "gang://mac-1,mac-1"`
- **THEN** the control plane SHALL reject the request with HTTP `400 Bad Request`
