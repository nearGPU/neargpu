# Spec Delta

## ADDED Requirements

### Requirement: Authenticated Overflow Shard Streaming for Remote Local Workers
The gateway SHALL expose `GET /internal/s3-overflow/{bucket}/{shard_file}` protected by `x-cluster-token`, streaming local emulator overflow shards from `.data/s3-overflow/` and rejecting path traversal or missing cluster authentication.

#### Scenario: Secondary Mac worker streams an emulator overflow shard from the gateway
- **WHEN** an authenticated worker requests `GET /internal/s3-overflow/inference-weights/model.gguf.part.00016` with a valid `x-cluster-token`
- **THEN** the gateway SHALL stream the matching shard bytes (`200 OK`), and SHALL return `401 Unauthorized` without a valid token or `400`/`404` for invalid or missing shard names

### Requirement: Per-Peer Gang VRAM and Model Memory Propagation
When dispatching `SpawnEngine` or worker bootstrap payloads, the gateway SHALL include `vramRequiredMb` and each gang member's advertised `vramMb` so workers can validate per-rank memory capacity before launching non-sharded fallback engines.

#### Scenario: Propagating model VRAM requirement and peer VRAM capacities to gang ranks
- **WHEN** the gateway claims a two-node `gang://` for a `49152` MiB model across two `32768` MiB standby nodes
- **THEN** each rank's `SpawnEngine` bootstrap payload SHALL carry `vramRequiredMb: 49152` and `vramMb: 32768` on both `GangPeerSpec` entries
