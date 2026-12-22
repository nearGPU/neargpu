# Proposal

## Why

Hands-on multi-Mac testing surfaced four operational gaps across distributed gang sharding, local multi-Mac weight distribution, model catalog tuning, and local secret seeding:
1. `gang://` currently requires users to hand-write a custom `MLX_DISTRIBUTED_BIN` wrapper (translating `MLX_JACCL_COORDINATOR` / `MLX_IBV_DEVICES`, unpacking multi-file MLX model folders, and bridging `--alias` / `--headless-worker`), allows Rank `0` to attempt loading an oversized model in `llama-server` when no sharding runner is configured, and omits `port` / `right_port` / `right_ip` from `mistral.rs`'s `RING_CONFIG` JSON.
2. Secondary Macs joining an `aws/aws-emulator`-backed local stack cannot pull models larger than `256 MiB` without manually copying files over `ssh`, catalog models and deployments cannot be updated or deleted once registered (`--extra-arg` and S3-synced `draft-dflash2` speculative decoding also require raw API calls or manual disk placement), and `SEED_LOCAL_DEFAULTS` inserts duplicate `apikey` rows on every Control Plane restart—resurrecting an operator-revoked dev key.

## What Changes

- **Control Plane Catalog Mutations, `draft-dflash2`, and Idempotent Dev-Key Seeding**:
  - Make `SEED_LOCAL_DEFAULTS` dev-key bootstrap lookup existing SHA-256 key hashes before inserting so Control Plane restarts neither duplicate `apikey` rows nor re-enable a revoked dev key.
  - Add authenticated `PATCH /api/v1/models/:id`, `DELETE /api/v1/models/:id`, and `DELETE /api/v1/deployments/:id` routes so operators can tune `contextLength`, `vramRequiredMb`, `speculativeDecoding`, and `extraArgs` in place or remove obsolete entries.
  - Extend `SpeculativeDecodingMode` with `"draft-dflash2"` (requiring `draftModelS3Uri`, with optional `draftSampling`: `"greedy"` | `"probabilistic"`).
- **Gateway Networked Overflow Shards and Per-Peer VRAM Metadata**:
  - Expose `x-cluster-token`-authenticated `GET /internal/s3-overflow/{bucket}/{shard_file}` on the Gateway worker control router (strictly confined to `.data/s3-overflow/` with path-traversal rejection) so remote/secondary Macs can stream emulator overflow shards (`16..N`) automatically without manual `ssh` `tar` copies.
  - Include each gang member's advertised `vramMb` on `GangPeerSpec` and pass `vramRequiredMb` on `WorkerBootstrapPayload` so workers can enforce per-rank VRAM safety when a sharding runner is absent.
- **Worker Runtime Turnkey MLX Sharding, Directory/Tar S3 Sync, `mistral.rs` Ring Fix, and `draft-dflash2`**:
  - Support directory checkpoints in `neargpu-node-agent seed-s3` (archiving directories deterministically as tar bundles recorded in the S3 shard manifest and unpacking them atomically inside `WORKER_CACHE_DIR` during `ensure_weights_from_s3`), and fall back to streaming missing emulator overflow shards from `GET <gateway_control_url>/internal/s3-overflow/{bucket}/{shard_file}`.
  - Upgrade `MlxBackend` to emit native MLX environment variables (`MLX_JACCL_COORDINATOR`, `MLX_IBV_DEVICES` pointing to a dedicated `N x N` RDMA device matrix JSON file, `MLX_HOSTFILE`, and `MLX_RANK`), provide a built-in `neargpu-node-agent mlx-distributed-serve` adapter that drives `mlx_lm` sharded ranks (`Rank 0` HTTP server with alias normalization + headless follower collective loop), and fail fast before OOM if `engine: "mlx"` falls back to single-node `llama-server` on a model where `vram_required_mb > rank0.vram_mb`.
  - Fix `build_mistralrs_ring_config_json` to emit `mistral.rs`'s exact `RingConfig` fields (`master_ip`, `master_port`, `port`, `right_ip`, `right_port`, `rank`, `world_size`) using distinct non-colliding `master_port` and Rank `0` ring `port` assignments.
  - Translate `SpeculativeDecodingMode::DraftDflash2` into `--spec-type draft-dflash2 --spec-draft-model <synced_draft_path>` (plus `--spec-draft-sampling <mode>` when configured), syncing the DFlash-2 draft `.gguf` from S3 automatically.
- **Operator CLI (`ngpu`) & Documentation**:
  - Add `ngpu models update <modelId>`, `ngpu models delete <modelId>`, `ngpu deployments delete <deploymentId>`, repeatable `--extra-arg <arg>` and `--spec-draft-sampling <greedy|probabilistic>` flags on `ngpu models push` / `update`, `--spec-type draft-dflash2`, and directory `--file <dir>` support for MLX model folders.
  - Update `docs/api-reference.md`, `docs/local-development.md`, and `AGENTS.md` to reflect model mutation/deletion, turnkey MLX folder pushing & sharding, `mistral.rs` gang readiness, automatic multi-Mac emulator shard streaming, and idempotent dev-key revocation.

## Capabilities

### New Capabilities

_(None — all changes extend existing platform capabilities.)_

### Modified Capabilities

- `control-plane`: Add idempotent `SEED_LOCAL_DEFAULTS` key seeding, `PATCH /api/v1/models/:id`, `DELETE /api/v1/models/:id`, `DELETE /api/v1/deployments/:id`, and `"draft-dflash2"` speculative decoding validation.
- `inference-gateway`: Add `x-cluster-token`-authenticated `/internal/s3-overflow/{bucket}/{shard_file}` streaming and include `vramRequiredMb` / per-peer `vramMb` in gang bootstrap metadata.
- `worker-runtime`: Add directory S3 packing/unpacking, networked overflow shard retrieval, native `MLX_JACCL_COORDINATOR` / `MLX_IBV_DEVICES` + built-in `mlx_lm` sharded runner & Rank `0` OOM guard, `mistral.rs` `RING_CONFIG` `port`/`right_port` schema fix, and S3-synced `draft-dflash2` execution.
- `operator-cli`: Add `ngpu models update|delete`, `ngpu deployments delete`, repeatable `--extra-arg`, `--spec-type draft-dflash2`, `--spec-draft-sampling`, and directory `--file` uploads on `ngpu models push`.

## Impact

- **Database & Control Plane (`packages/db`, `apps/control-plane`)**: Adds `"draft-dflash2"` and optional `draftSampling` to `SpeculativeDecodingConfig` JSONB type (no destructive SQL migration required), idempotent hash check in `seedDefaultLocalCatalog`, and `PATCH`/`DELETE` routes in `apps/control-plane/src/app.ts`.
- **Protocol & Gateway (`crates/protocol`, `crates/gateway`)**: Backward-compatible `#[serde(default)]` fields (`vram_required_mb` on `WorkerBootstrapPayload`, `vram_mb` on `GangPeerSpec`, `DraftDflash2` + `draft_sampling` on `SpeculativeDecodingConfig`) and `GET /internal/s3-overflow/{bucket}/{shard_file}` on `build_worker_control_router`.
- **Worker Runtime (`crates/node-agent`)**: Updates `src/s3_sync.rs` (tar directory packing/unpacking + HTTP overflow fallback) and `src/engine.rs` (`MlxBackend` JACCL/IBV files, `mlx-distributed-serve` runner, Rank `0` OOM guard, `MistralRsBackend` `RING_CONFIG` fix, `DraftDflash2` CLI translation).
- **CLI, Docs & Offline E2E (`packages/cli`, `docs/`, `AGENTS.md`, `scripts/e2e-offline.ts`)**: New CLI subcommands/flags, updated operational guides, and offline E2E verification of directory S3 sync, networked overflow shard streaming, catalog `PATCH`/`DELETE`, and Rank `0` OOM failover.
