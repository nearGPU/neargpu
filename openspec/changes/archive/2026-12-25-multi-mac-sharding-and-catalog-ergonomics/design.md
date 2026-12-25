# Design

## Context

See `proposal.md` for motivation and the delta specs for behavioral requirements. Real-world multi-Mac runs exposed four architectural friction points:

1. **Distributed sharding & ring schemas (`crates/node-agent/src/engine.rs`)**:
   - `MlxBackend` currently sets `JACCL_COORDINATOR` and embeds `devices` inside `MLX_HOSTFILE`, whereas Apple MLX's `jaccl` RDMA backend reads `MLX_JACCL_COORDINATOR` and `MLX_IBV_DEVICES` (a standalone JSON file containing the `N x N` RDMA interface matrix).
   - Without `MLX_DISTRIBUTED_BIN` set, `MlxBackend` falls back to loading the entire model in `llama-server` on Rank `0` even when `model.vram_required_mb` exceeds Rank `0`'s single-Mac VRAM (`vram_mb`), risking OOM instead of failing fast to `fallbackProviders`.
   - `build_mistralrs_ring_config_json` writes `listen_addr`/`right_peer_addr`/`left_peer_addr` instead of `mistral.rs`'s `RingConfig` schema (`master_ip`, `master_port`, `port`, `right_ip`, `right_port`, `rank`, `world_size`).
2. **Multi-file MLX checkpoints & remote emulator overflow shards (`crates/node-agent/src/s3_sync.rs`, `crates/gateway/src/main.rs`)**:
   - `seed-s3` assumes `--file` is a single regular file, whereas MLX models are folders (`config.json`, `tokenizer.json`, `model-*.safetensors`).
   - When `seed-s3` targets `aws/aws-emulator` (`127.0.0.1:9297`), shards `>= 16` (`> 256 MiB`) spill into `.data/s3-overflow/` on the seeding host, leaving a second Mac unable to download those shards without a manual `ssh ... tar` copy.
3. **Catalog immutability & DFlash-2 draft modes (`apps/control-plane`, `packages/cli`, `crates/protocol`)**:
   - `models` and `deployments` have no `PATCH` or `DELETE` routes, `ngpu models push` lacks `--extra-arg`, and `SpeculativeDecodingMode` omits `draft-dflash2` + `draftSampling`.
4. **Non-idempotent local dev-key seeding (`apps/control-plane/src/server.ts`)**:
   - `seedDefaultLocalCatalog` inserts a new enabled `apikey` row for `ngpu_sk_local_dev_harness_key_0001` on every restart because `apikey.key` is not checked before insertion.

## Goals / Non-Goals

**Goals:**
- Make `SEED_LOCAL_DEFAULTS` dev-key bootstrap idempotent across restarts while respecting operator key revocation.
- Provide `PATCH /api/v1/models/:id`, `DELETE /api/v1/models/:id`, `DELETE /api/v1/deployments/:id`, repeatable `--extra-arg`, and S3-synced `draft-dflash2` (`--spec-draft-sampling`).
- Enable zero-manual-copy multi-Mac model pulls against `aws/aws-emulator` via `GET /internal/s3-overflow/{bucket}/{shard_file}` on the Gateway and directory tar packing/unpacking in `s3_sync`.
- Align `MlxBackend` (`MLX_JACCL_COORDINATOR`, `MLX_IBV_DEVICES`, built-in `mlx_lm` sharded runner, Rank `0` OOM guard) and `MistralRsBackend` (`master_ip`, `master_port`, `port`, `right_ip`, `right_port`) with upstream runtimes without adding new Cargo crate dependencies.

**Non-Goals:**
- Hot-reloading an already-warm worker's `llama-server` flags mid-request when `PATCH /api/v1/models/:id` runs (existing warm workers drain/idle-unload normally; the next wake uses the updated catalog spec).
- Bundling Python or `mlx-lm` wheels inside the Rust binary (the built-in runner invokes `MLX_PYTHON_BIN` / `python3 -c ...` when `mlx_lm` is installed on the Mac, or `MLX_DISTRIBUTED_BIN` when explicitly provided).

## Decisions

### 1. Idempotent Dev-Key Bootstrap & Catalog `PATCH`/`DELETE`

- **Decision**:
  - Add `ensureBootstrapInferenceApiKey(db, input, rawKey)` in `apps/control-plane/src/keys.ts`: compute `hashed = await sha256Hex(rawKey)`, query `apikey` for `eq(apikey.key, hashed)`, and return early without inserting or modifying `enabled` if any row already exists.
  - Add `PATCH /api/v1/models/:id`: validate partial updates (`displayName`, `hfRepo`, `s3Uri`, `format`, `engine`, `vramRequiredMb`, and partial/merged `engineConfig` fields including `speculativeDecoding: null` to clear speculation and `extraArgs`), merge onto the existing row's `engineConfig`, and return the updated model (`200 OK`, or `404` if unknown).
  - Add `DELETE /api/v1/deployments/:id` and `DELETE /api/v1/models/:id`: Leverage existing Drizzle foreign-key rules (`deployments.modelId` `onDelete: "cascade"`, `workerLeases.deploymentId` `onDelete: "cascade"`, `usageEvents.deploymentId` `onDelete: "set null"`, `loraAdapters.baseModelId` / `adaptationJobs.baseModelId` `onDelete: "set null"`), preserving historical usage telemetry.
  - Add `"draft-dflash2"` to `SpeculativeDecodingMode` (`packages/db`, `apps/control-plane`, `crates/protocol`) requiring `draftModelS3Uri`, plus optional `draftSampling` (`"greedy" | "probabilistic"`), translated in `crates/node-agent/src/engine.rs` to `--spec-type draft-dflash2 --spec-draft-model <draft_path>` (and `--spec-draft-sampling <mode>` when set).

### 2. Directory Tarball S3 Sync & Authenticated Gateway Overflow Shard Endpoint

- **Decision**:
  - **Directory Packing/Unpacking (`crates/node-agent/src/s3_sync.rs`)**:
    - Extend `ShardedWeightManifest` with `#[serde(default)] archive_format: Option<String>` (`None` for single files, `Some("tar")` for directories).
    - When `seed_file_to_s3` receives a directory path (`metadata.is_dir()`), create a temporary `.tar` archive via system `tar -cf <tmp.tar> -C <dir> .`, upload its 16 MiB shards + manifest (`archiveFormat: "tar"`), and remove `<tmp.tar>`.
    - When `ensure_weights_from_s3` downloads/verifies a manifest with `archive_format == Some("tar")`, inspect every tar entry via `tar -tf` to reject absolute paths or `..` components before extracting atomically into `<local_file>.dir.tmp` -> rename to `<local_file>.dir` (writing a `.verified-bytes` stamp matching `manifest.total_bytes` for instant warm cache hits) and return `<local_file>.dir`.
  - **Networked Overflow Shards (`GET /internal/s3-overflow/{bucket}/{shard_file}` on `crates/gateway`)**:
    - Mount `/internal/s3-overflow/{bucket}/{shard_file}` on `build_worker_control_router` (enforcing `x-cluster-token`).
    - Validate that neither `{bucket}` nor `{shard_file}` is empty, starts with `.`, or contains `/`, `\`, or `..`, and that `{shard_file}` contains `.part.`. Stream `<overflow_root>/{bucket}/{shard_file}` (`GATEWAY_S3_OVERFLOW_DIR` defaulting to `.data/s3-overflow`) using `ReaderStream::new(tokio::fs::File)`.
    - Pass optional `(gateway_control_url, cluster_token)` into `s3_sync::ensure_weights_from_s3`: if an overflow shard is not found on the local disk, fetch it via `GET {gateway_control_url}/internal/s3-overflow/{bucket}/{shard_file}` with `x-cluster-token`.
- **Alternatives Considered**: Replacing `aws/aws-emulator` with a second Docker container (e.g., MinIO/Garage). Rejected because a 35-line authenticated route on `neargpu-gateway` requires zero extra containers, zero extra ports (reuses the Gateway URL + `x-cluster-token` the standby worker already dials!), and stays 100% offline-testable.

### 3. Turnkey MLX Sharding (`MLX_JACCL_COORDINATOR`, `MLX_IBV_DEVICES`, `mlx_lm` Bridge, Rank `0` OOM Guard) & `mistral.rs` `RING_CONFIG`

- **Decision**:
  - **Native MLX Env & Files (`crates/node-agent/src/engine.rs`)**:
    - For `GangTransport::Jaccl`, write `<gang_id>-mlx-ibv-devices-rank-<rank>.json` containing the pure `N x N` RDMA interface array (`[[null, "rdma_en2"], ["rdma_en3", null]]`) and set both `MLX_IBV_DEVICES=<ibv_path>` and `MLX_JACCL_COORDINATOR=<coordinator_addr>` (while keeping `MLX_HOSTFILE` and `JACCL_COORDINATOR` for backward compatibility).
  - **Built-in `mlx_lm` Distributed Bridge**:
    - When `MLX_DISTRIBUTED_BIN` is unset and `gang` is `Some(g)`, probe whether `MLX_PYTHON_BIN` (or `python3`) can `import mlx_lm` AND `weights_path.is_dir()` (an unpacked MLX checkpoint folder). If available, launch an inline/embedded Python distributed driver via `python3 -c <DRIVER_SCRIPT>` that initializes `mx.distributed.init()`, loads the sharded model (`mlx_lm`) across all ranks in lockstep, runs a collective generation loop on follower ranks (`rank >= 1`), and serves `/health` + `/v1/chat/completions` (mapping incoming `"model": "<alias>"` to the loaded sharded model) on Rank `0`!
  - **Rank `0` VRAM OOM Guard**:
    - Add `#[serde(default)] pub vram_required_mb: u32` to `WorkerBootstrapPayload` and `#[serde(default)] pub vram_mb: u32` to `GangPeerSpec`.
    - When `MlxBackend` runs in a `gang` without `MLX_DISTRIBUTED_BIN` and without an `mlx_lm` sharding runtime (falling back to Rank `0` `llama-server` + `gang-ring-worker`), check Rank `0`'s `peer.vram_mb`: if `rank0_vram_mb > 0 && vram_required_mb > rank0_vram_mb` (unless `MLX_ALLOW_UNSHARDED_FALLBACK=1` is explicitly set for single-Mac emulation), fail immediately with an explicit error (`"gang model requires {vram_required_mb} MiB VRAM, which exceeds Rank 0 single-node capacity ({rank0_vram_mb} MiB) without MLX_DISTRIBUTED_BIN or mlx_lm sharding runtime"`) so Rank `0` never attempts an unsharded load that exceeds its unified memory, and the Gateway fails over cleanly to `fallbackProviders`.
  - **`mistral.rs` `RING_CONFIG` Fix**:
    - Update `build_mistralrs_ring_config_json(gang)`:
      - `master_ip = peers[0].peer_addr`
      - `master_port = peers[0].collective_port`
      - `ring_port(idx) = peers[idx].collective_port.saturating_add(world as u16)` (ensuring Rank `0`'s `port` never collides with `master_port`!)
      - Emit `{ "master_ip", "master_port", "port": ring_port(my_idx), "right_ip": right.peer_addr, "right_port": ring_port(right_idx), "rank": gang.rank, "world_size": gang.world_size }`.

## Risks / Trade-offs

- **[Risk] Malicious tar archive entries (`../`) in untrusted S3 buckets** → **Mitigation**: Validate all `tar -tf` entry paths in Rust before extraction, rejecting any entry that is absolute (`/`), contains `..`, or is a symlink/device special file (`tar --no-same-owner`).
- **[Risk] Path traversal on `/internal/s3-overflow/{bucket}/{shard_file}`** → **Mitigation**: Require `x-cluster-token`, reject any segment containing `/`, `\`, `..`, or leading `.`, require `.part.` in `shard_file`, and verify canonicalized path starts with canonicalized `overflow_root`.
