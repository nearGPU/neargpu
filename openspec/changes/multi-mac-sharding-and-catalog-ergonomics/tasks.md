# Tasks

## 1. Control Plane Idempotent Dev-Key Seeding, Catalog `PATCH`/`DELETE` & `"draft-dflash2"`

- [x] 1.1 Extend `SpeculativeDecodingConfig` (`"draft-dflash2"` and `draftSampling`) in `packages/db` (`src/schema.ts`), implement `ensureBootstrapInferenceApiKey` in `apps/control-plane` (`src/keys.ts`, `src/server.ts`) so `SEED_LOCAL_DEFAULTS` preserves existing key state across restarts without duplicate rows, add `PATCH /api/v1/models/:id`, `DELETE /api/v1/models/:id`, and `DELETE /api/v1/deployments/:id` in `apps/control-plane/src/app.ts`, add unit tests in `apps/control-plane/src/control-plane.test.ts`, and document the new endpoints and `"draft-dflash2"` fields in `docs/api-reference.md`, verifying `bun run check` passes

## 2. Protocol & Gateway Overflow Shard Streaming & Per-Peer Gang VRAM Metadata

- [ ] 2.1 Add `SpeculativeDecodingMode::DraftDflash2`, `draft_sampling`, `WorkerBootstrapPayload::vram_required_mb`, and `GangPeerSpec::vram_mb` in `crates/protocol`, populate them in `crates/gateway` (`src/coordinator.rs`, `src/tunnel.rs`), implement `x-cluster-token`-authenticated `GET /internal/s3-overflow/{bucket}/{shard_file}` with path-traversal protection in `crates/gateway/src/main.rs`, add Rust unit and HTTP integration tests in `crates/protocol` and `crates/gateway`, and document `/internal/s3-overflow` and `GATEWAY_S3_OVERFLOW_DIR` in `docs/api-reference.md`, verifying `bun run check` passes

## 3. Worker Runtime Directory Tarball S3 Sync, Overflow Fallback, Turnkey MLX Sharding, OOM Guard & `mistral.rs` Ring Fix

- [ ] 3.1 Add directory tar packing/unpacking (`archiveFormat: "tar"`) and `/internal/s3-overflow` HTTP fallback in `crates/node-agent/src/s3_sync.rs`, emit `MLX_JACCL_COORDINATOR` and standalone `MLX_IBV_DEVICES` JSON files plus the built-in `mlx_lm` sharded distributed driver and Rank `0` single-node VRAM OOM guard on `MlxBackend`, fix `build_mistralrs_ring_config_json` (`master_ip`, `master_port`, `port`, `right_ip`, `right_port`, `rank`, `world_size`), and translate `DraftDflash2` (`--spec-type draft-dflash2`, `--spec-draft-model`, `--spec-draft-sampling`) in `crates/node-agent/src/engine.rs`, add Rust unit and integration tests in `crates/node-agent`, and document `MLX_PYTHON_BIN` and `MLX_ALLOW_UNSHARDED_FALLBACK` in `docs/api-reference.md`, verifying `bun run check` passes

## 4. `ngpu` CLI Model/Deployment Mutations, `--extra-arg`, Directory Push & Updated Multi-Mac Guides

- [ ] 4.1 Add `ngpu models update <id>`, `ngpu models delete <id>`, `ngpu deployments delete <id>`, repeatable `--extra-arg <arg>`, `--spec-type draft-dflash2`, `--spec-draft-sampling`, and directory `--file <dir>` uploads in `packages/cli/src/cli.ts`, add CLI unit tests in `packages/cli/src/cli.test.ts`, and update `docs/local-development.md`, `docs/cloud-deployment.md`, and `AGENTS.md` for in-place model updates, automatic multi-Mac overflow shard streaming, turnkey MLX folder sharding, `mistral.rs` gang readiness, and persistent dev-key revocation, verifying `bun run check` passes

## 5. Offline End-to-End Overflow Streaming, Directory Sync, Catalog Mutation & OOM-Guarded Failover Verification

- [ ] 5.1 Extend `scripts/e2e-offline.ts` to verify `ngpu models update` (`--context-length`, `--extra-arg`) and `ngpu deployments delete` / `ngpu models delete`, directory checkpoint `seed-s3` + networked `/internal/s3-overflow/{bucket}/{shard_file}` pull without local `.data/s3-overflow/` access, and two-node `gang://` execution covering both sharded runner invocation and Rank `0` single-node VRAM OOM-guard failover to `local-aws-emulator`, verifying `bun run check` and `bun run e2e:offline` pass

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `multi-mac-sharding-and-catalog-ergonomics` once all atomic task commits are reviewed and verified.
