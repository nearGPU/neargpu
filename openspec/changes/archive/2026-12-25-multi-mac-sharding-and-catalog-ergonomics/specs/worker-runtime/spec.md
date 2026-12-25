# Spec Delta

## ADDED Requirements

### Requirement: Directory Tarball S3 Sync and Networked Overflow Fallback
The worker node agent SHALL pack directory checkpoints as tar archives during `seed-s3`, unpack tar-backed manifests atomically in `WORKER_CACHE_DIR`, and fetch missing local-emulator overflow shards from the gateway's `/internal/s3-overflow/{bucket}/{shard_file}` route.

#### Scenario: Seeding and syncing a multi-file MLX model directory across machines
- **WHEN** `seed-s3` uploads a local model directory and a remote worker without local `.data/s3-overflow/` access runs `ensure_weights_from_s3` with `gateway_control_url` and `cluster_token`
- **THEN** the worker SHALL pull S3 shards and any overflow shards via `/internal/s3-overflow/...`, unpack the directory into its local cache, and pass the unpacked directory path to the engine backend

### Requirement: Turnkey MLX Sharded Runner, OOM Guard, and Validated Ring Schemas
`MlxBackend` SHALL export `MLX_JACCL_COORDINATOR` and an `MLX_IBV_DEVICES` file, provide a built-in `mlx_lm` sharded runner, reject single-node fallback when `vramRequiredMb` exceeds Rank `0`'s `vramMb`, write `port`/`right_ip`/`right_port` in `mistral.rs` `RING_CONFIG`, and sync `draft-dflash2` draft weights.

#### Scenario: Refusing oversized single-node gang fallback when no MLX sharding runtime exists
- **WHEN** `MlxBackend` receives a `gang` bootstrap with `vramRequiredMb: 49152`, Rank `0` `vramMb: 32768`, and neither `MLX_DISTRIBUTED_BIN` nor `mlx_lm` is available
- **THEN** `MlxBackend` SHALL return an explicit startup error rather than loading the unsharded model onto Rank `0`, allowing the gateway to fail over to `fallbackProviders`

#### Scenario: Writing valid mistral.rs RING_CONFIG and translating draft-dflash2 flags
- **WHEN** `neargpu-node-agent` prepares a multi-rank `mistral-rs` `RING_CONFIG` or starts `llama-server` with `speculativeDecoding.mode: "draft-dflash2"`
- **THEN** `RING_CONFIG` SHALL include `master_ip`, `master_port`, `port`, `right_ip`, `right_port`, `rank`, and `world_size` without port collision on Rank `0`, and `llama-server` SHALL receive `--spec-type draft-dflash2 --spec-draft-model <synced_draft_path>`
